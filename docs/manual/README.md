# The PintailDB manual

The user manual, published at https://pintaildb.github.io/pintaildb/ by `.github/workflows/docs.yml` on every
push to `main` that changes it. The pages are Markdown in `src/`, their order and titles in `src/SUMMARY.md`
(the sidebar, and the previous and next links). The site around them, with its home page, layout and search,
is a SvelteKit app in [`docs/site`](../site); to add a page, write it here and add a line to `SUMMARY.md`.
What the manual covers, and what is still to come, is in [`docs/DOCUMENTATION_PLAN.md`](../DOCUMENTATION_PLAN.md).

## Build and preview

You need Node 20 or later.

```bash
cd docs/site
npm ci
npm run dev                          # http://localhost:5173, reloads as you edit; no search
npm run build && npm run preview     # the site as published, with search
```

The build fails on a link to a page or a heading that doesn't exist. Link to other pages by their file
(`../data/csv.md#options`); the site turns that into the page's address. Code blocks are highlighted for
`sql`, `bash`, `rust`, `toml`, `python`, `c` and `json`; a ` ```text ` block is shown as the output of the
block above it. An image is built into the page (`![what it shows](../../../images/name-light.svg)`, with its path from the page);
if there is a `name-dark.svg` next to a `name-light.svg`, the dark theme shows that one.

A line `<!-- benchmark chart -->` becomes the chart of the TPC-H results. It is drawn from the tables of the README's Performance
section when the site is built (`docs/site/src/lib/server/benchmark.js`), so a release only has to change the README.

## Examples are tested

`tools/doccheck.py` runs the examples and compares their output with the page; CI runs it on every pull
request (the `sqllogictest` job), so an engine change that alters an example's result fails there.

```bash
cargo build --release -p pintaildb-cli
python3 tools/doccheck.py --pintail target/release/pintaildb                # every page
python3 tools/doccheck.py --pintail target/release/pintaildb --page shell   # pages whose path contains "shell"
python3 tools/doccheck.py --pintail target/release/pintaildb --bless        # write the actual output into the pages
```

When you write a page:

| Write | And it |
|---|---|
| ` ```sql ` | runs in the page's session: one shell for the whole page, so tables and `.mode` carry over |
| ` ```text ` right after a block that ran | is compared with that block's output |
| `<!-- doccheck: db shop.db -->` | makes the SQL blocks after it run on that database file, in the page's own empty folder |
| ` ```bash,run ` | runs with bash, `pintaildb` on the PATH (for files the page reads, and shell commands) |
| ` ```sql,no-run ` | is shown, not run (a query on files the reader has and the page doesn't make) |
| ` ```text,no-check ` | is shown, not compared (timings, anything that changes from run to run) |
| `<!-- doccheck: skip -->` | turns the page off |

A block that runs with no ` ```text ` after it must still not print an error. Other blocks (` ```bash ` without
`run`, Python, Rust, C) are not run yet. Paste output from a real run, and keep it short with `LIMIT`.

Keep the lines of SQL to 80 characters, so that readers don't have to scroll sideways.
`python3 tools/sql_format.py` breaks the statements that are longer, with a line per clause, and lists the
long lines it leaves to you (syntax summaries, statements with comments).

## The function reference

`src/functions/` is generated; don't edit it by hand. The descriptions and examples are in
`crates/pintaildb-core/src/function/descriptions.json`, which `pintaildb_functions()` also shows. To add or
change one, edit that file (a function that is new goes at the end), then:

```bash
python3 tools/function_docs.py rust                                    # the engine's table
cargo build --release -p pintaildb-cli
python3 tools/function_docs.py pages --pintail target/release/pintaildb  # the pages, with each example's result
```

## The release notes

`src/more/release-notes.md` takes its text from `CHANGELOG.md` at the top of the repository, with an
`<!-- include: CHANGELOG.md -->` line. Write changes there, under `## Unreleased`; the section of a version stays
as it was released. A release renames `## Unreleased` to its version.

## The settings page

`src/config/settings.md` is generated from `pintaildb_settings()` too. The descriptions of the core settings
are in `tools/setting_descriptions.json`, which `tools/generate_settings.py` writes into
`crates/pintaildb-database/src/settings_table.rs`; those of the Parquet and Azure settings are in
`crates/pintaildb-database/src/settings.rs` and `crates/pintaildb-azure/src/lib.rs`. After adding or changing a
setting, run `python3 tools/settings_page.py --pintail target/release/pintaildb`. The groups, and the defaults that
depend on the machine (shown as a note instead of a value), are kept in that script.

Write for people who use PintailDB, not for people who work on it: what it does and how to use it, not how it
is built. The one exception is `src/introduction/how-it-works.md`, which explains the engine to the same readers.
