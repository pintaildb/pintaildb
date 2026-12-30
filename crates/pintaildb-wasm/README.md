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

- One thread, and `memory_limit` is 2 GB; there are no temporary files.
- No remote files and none of the other built-in extensions, and no data generators of TPC-H and TPC-DS. Fetch a file in the page and register it.
- How deep a query can nest depends on the stack the browser gives a worker: about 30 function calls or brackets in one
  another, 150 `WITH` queries that each read the one before, or 300 joins in Chromium. Deeper ones give an error.
  `max_expression_depth` is 250.
- Values that nest several hundred levels, such as `json_structure` of JSON 2,000 levels deep, can still end the module;
  the database then has to be opened again.
- Files are in memory: they are gone when the page is closed.

## Build and test

It needs Rust's target `wasm32-wasip1` and the [WASI SDK](https://github.com/WebAssembly/wasi-sdk) for the C code of zstd
and ring:

```bash
export CC_wasm32_wasip1=$WASI_SDK_PATH/bin/clang AR_wasm32_wasip1=$WASI_SDK_PATH/bin/llvm-ar
export CFLAGS_wasm32_wasip1="--sysroot=$WASI_SDK_PATH/share/wasi-sysroot"
CARGO_PROFILE_RELEASE_DEBUG=0 cargo build --release --target wasm32-wasip1 -p pintaildb-wasm
$WASI_SDK_PATH/bin/llvm-strip -o crates/pintaildb-wasm/js/pintaildb.wasm target/wasm32-wasip1/release/pintaildb_wasm.wasm
```

`python3 -m http.server` in this folder and `test/browser.html` test the API in a browser. `smoke.mjs` runs the program
`pintaildb-wasm.wasm`, which the same build makes, on queries in node.
