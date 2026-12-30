# pintaildb-wasm

PintailDB for web pages: the engine compiled to WebAssembly, with a JavaScript API. Queries run in a Web Worker, so they
do not hold up the page, and the data stays in the browser. It is a trial, tried in Chromium only, and not published.

## Use it

Serve the folder `js` with `pintaildb.wasm` in it, and import `index.js`:

```js
import { PintailDB } from './js/index.js';

const db = await PintailDB.open();
const con = await db.connect();

const { rows } = await con.query('SELECT 42 AS answer');
console.log(rows[0].answer); // 42

// parameters: a list for ?, an object for $name
await con.query('SELECT * FROM range(10) t(n) WHERE n > ?', [5]);
```

Query a file the user picked. It is read piece by piece, not loaded whole:

```js
await db.registerFile('sales.parquet', input.files[0]);
const { rows } = await con.query("SELECT region, sum(amount) AS total FROM 'sales.parquet' GROUP BY region");
```

Write a file and get its bytes:

```js
await con.query("COPY (SELECT * FROM 'sales.parquet' LIMIT 100) TO 'first.csv'");
const bytes = await db.readFile('first.csv');
```

Open a database file, and keep it after changes:

```js
const db = await PintailDB.open({ path: 'my.db', files: { 'my.db': await file.arrayBuffer() } });
const con = await db.connect();
await con.query('CREATE TABLE notes (text VARCHAR); CHECKPOINT');
const changed = await db.readFile('my.db'); // the bytes to save
```

Pass the bytes of a database, as here: a `File` or `Blob` can only be read.

`con.queryArrow(sql)` gives an Arrow IPC stream, which `tableFromIPC` of the `apache-arrow` package reads. It is the better
way for large results. `db.close()` ends the database, and `db.terminate()` stops it in the middle of a query.

| SQL | JavaScript |
|---|---|
| `INTEGER` and smaller, `FLOAT`, `DOUBLE` | number |
| `BIGINT`, `HUGEINT` (also `count(*)` and `sum`) | bigint |
| `BLOB` | Uint8Array |
| `LIST`, `STRUCT`, `MAP` | array, object, Map |
| `DECIMAL`, dates, times and all others | the text SQL shows |

## Limits

- One thread, and `memory_limit` is 2 GB; there are no temporary files. A query that needs more than about 512 MB above
  what is in use already gets slower, as the module's memory then grows in small steps.
- No remote files and none of the other built-in extensions, and no data generators of TPC-H and TPC-DS. Fetch a file in the page and register it.
- How deep a query can nest depends on the stack the browser gives a worker: about 30 function calls or brackets in one
  another, 120 `WITH` queries that each read the one before, or 260 joins in Chromium. Deeper ones give an error.
  `max_expression_depth` is 250.
- Values that nest very deep, such as `json_structure` of JSON 3,000 levels deep, can still end the module; the database
  then has to be opened again.
- Tables with structs about 200 levels deep can be made and read, but `IMPORT DATABASE`, `COPY FROM DATABASE` and
  `COPY FROM` a CSV or JSON file give an error for them.
- Files are in memory: they are gone when the page is closed.

## Build and test

The manual has [every step](../../docs/manual/src/interfaces/browser.md#build), from a fresh checkout to a page. The build
needs Rust's target `wasm32-wasip1` and the [WASI SDK](https://github.com/WebAssembly/wasi-sdk) 35 for the C code of zstd
and ring. Its result is `js/pintaildb.wasm`.

- `test/browser.html` tests the API in a browser: `python3 -m http.server` in this folder serves it.
- `node test/engine.mjs js/pintaildb.wasm` tests the same module in node, without a worker.
- `node smoke.mjs ../../target/wasm32-wasip1/release/pintaildb-wasm.wasm` compares the answers of queries with those of a
  native build. That program is made by the same build.
