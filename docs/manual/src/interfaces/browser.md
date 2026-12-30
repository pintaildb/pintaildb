# Browser (WebAssembly)

> **This is a trial, tried in Chromium only.** There is no package to download: you build it from source.

PintailDB can run inside a web page. The engine is compiled to WebAssembly and has a JavaScript API. Queries run in a
Web Worker, so they do not hold up the page, and the data stays in the browser. To work with SQL in a browser without
writing a page yourself, use the [notebook](notebook.md).

## Build

The crate's
[README](https://github.com/pintaildb/pintaildb/blob/main/crates/pintaildb-wasm/README.md#build-and-test) has the
commands. The result is the folder `js`, with `pintaildb.wasm` in it. Serve that folder with your page. The module is
large, so have your server compress it.

## Query

```js
import { PintailDB } from './js/index.js';

const db = await PintailDB.open();
const con = await db.connect();

const { rows } = await con.query('SELECT 42 AS answer');
console.log(rows[0].answer); // 42
```

To query a file that the user picked, give it a name first:

```js
await db.registerFile('sales.parquet', input.files[0]);
const { rows } = await con.query("SELECT region, sum(amount) AS total FROM 'sales.parquet' GROUP BY region");
```

The README also shows parameters, database files, reading back files that a query wrote, and results in the Arrow format.

## Limits

- Queries use one thread, and `memory_limit` is 2 GB. There are no temporary files, so a query that needs more memory
  fails.
- Files are in memory. They are gone when the page is closed, unless the page saves them.
- There are no [remote files](../data/remote.md): fetch a file in the page and register it. The other built-in
  extensions, such as Excel, Iceberg, full-text search and machine learning, are left out too, and so are the data
  generators of TPC-H and TPC-DS.
- Queries can nest less deep than elsewhere: about 30 function calls or brackets in one another in Chromium. Deeper ones
  give an error.
