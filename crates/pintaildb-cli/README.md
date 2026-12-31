# pintaildb-cli

The `pintaildb` shell: type SQL at a prompt and see each result as a table, or run SQL from scripts, files and pipes.

## Install it

On Linux and macOS:

```bash
curl -fsSL https://pintaildb.github.io/pintaildb/install.sh | bash
```

Or with [Homebrew](https://brew.sh):

```bash
brew install pintaildb/tap/pintaildb
```

Or build it from this repository; the shell is then `target/release/pintaildb`:

```bash
cargo build --release -p pintaildb-cli
```

Or run it in Docker, on the files of the current folder
([how to use the image](https://hub.docker.com/r/pintaildb/pintaildb-cli)):

```bash
docker run --rm -it --user "$(id -u):$(id -g)" -v "$PWD:/data" pintaildb/pintaildb-cli
```

## Examples

### Work at the prompt

```bash
pintaildb            # a database in memory
pintaildb shop.db    # a database file, made if it does not exist
```

End a statement with a semicolon. Tab completes names, `.help` lists the dot commands, and `.quit` leaves.

### Run SQL and exit

```bash
pintaildb shop.db -c "CREATE TABLE items AS SELECT 'pen' AS name, 1.50 AS price"
pintaildb shop.db "SELECT * FROM items"
pintaildb shop.db -f report.sql
echo "SELECT count(*) FROM 'data/*.parquet';" | pintaildb
```

The exit code is 1 when a statement failed, and 0 otherwise.

### Convert a file

```bash
pintaildb -c "COPY (SELECT * FROM 'sales.csv') TO 'sales.parquet'"
pintaildb -json -c "SELECT * FROM 'sales.parquet' LIMIT 10" > sales.json
```

### Use dot commands

| Command | What it does |
|---|---|
| `.tables`, `.schema` | list the tables, or show how they were made |
| `.mode markdown` | print results as Markdown; also `csv`, `json`, `line` and more |
| `.timer on` | show how long each statement takes |
| `.read file.sql` | run a file |
| `.once out.txt` | write the next result to a file, in the current mode |

### Open the notebook

```bash
pintaildb notebook shop.db
```

This opens [`pintaildb-notebook`](../pintaildb-notebook/) in your browser.

## Learn more

- [The shell in the manual](https://pintaildb.github.io/pintaildb/interfaces/shell/): every option, command and output
  mode
- [`DESIGN.md`](DESIGN.md): how the shell works, how to add a command, and what each file does
