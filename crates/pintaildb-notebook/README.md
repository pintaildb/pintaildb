# pintaildb-notebook

A notebook in your browser: write SQL in cells, and see each result under its cell as a table or a chart. It runs on
your own computer, and nothing is sent anywhere else. Notebooks are saved as small `.pnb` files that you can keep in
git, and can also run without a browser, for reports and checks.

## Get it

You need nothing extra: it is in the [`pintaildb` shell](../pintaildb-cli/) and in the
[Python package](../pintaildb-python/).

```bash
pintaildb notebook shop.db
python -m pintaildb notebook shop.db
```

[`pintaildb-server`](../pintaildb-server/) can serve it to a team, with a login for each user.

## Examples

### Open it

```bash
pintaildb notebook                  # a database in memory
pintaildb notebook sales.db         # a database file
pintaildb notebook report.pnb       # a notebook, with the database it was saved with
pintaildb notebook trips.parquet    # a data file
```

It prints a link and opens it in your browser. Press Ctrl+C in the terminal to stop.

### Run a notebook without a browser

```bash
pintaildb notebook sales.pnb --run                                          # exit code 1 if a cell fails
pintaildb notebook sales.pnb --run --set region=south --report sales.html   # with an input, as a report
pintaildb notebook sales.pnb --run --output out                             # each named cell's rows as Parquet
```

### Start it from a Python program

```python
import pintaildb

con = pintaildb.connect("shop.db")
nb = con.notebook()   # on this connection's database
nb.stop()
```

### Start it from a Rust program

```rust,no_run
use pintaildb::Database;
use pintaildb_notebook::{DEFAULT_PORT, LOCAL, server::Server};
use std::sync::Arc;

fn main() -> pintaildb::Result<()> {
    let db = Arc::new(Database::open("shop.db", false)?);
    // no notebook file, the current folder, and the page may stop the server
    let server = Server::on(db, None, None, LOCAL, DEFAULT_PORT, false, None)?;
    println!("{}", server.url());
    std::thread::park();
    Ok(())
}
```

## Build it from source

The page is a web app, built with Node.js before the Rust code, which puts it into the program. Without the first
step, the program serves a page that says the web app is missing:

```bash
(cd crates/pintaildb-notebook/web && npm ci && npm run build)
cargo run --release -p pintaildb-notebook -- shop.db
```

## Learn more

- [The notebook in the manual](https://pintaildb.github.io/pintaildb/interfaces/notebook/)
- [`DESIGN.md`](DESIGN.md): how the page and the server work, where to add things, and what each file does
