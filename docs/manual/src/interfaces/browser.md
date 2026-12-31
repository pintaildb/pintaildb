# Browser (WebAssembly)

> **This is a trial, tried in Chromium only.** There is no package to download: you build it from source.

PintailDB can run inside a web page. The engine is compiled to WebAssembly and has a JavaScript API. Queries run in a
Web Worker, so they do not hold up the page, and the data stays in the browser. To work with SQL in a browser without
writing a page yourself, use the [notebook](notebook.md).

## Build

You need:

- `git` and `curl`
- [rustup](https://rustup.rs) and the C compiler that Rust links with. The checkout's `rust-toolchain.toml` selects
  Rust 1.95.
- the [WASI SDK](https://github.com/WebAssembly/wasi-sdk/releases/tag/wasi-sdk-35) 35, for the parts that are written
  in C
- about 9 GB of free memory

The steps are tested on Linux (x86_64). The WASI SDK is there for macOS too: change the name of its file in step 2.

1. Get the source, and Rust's target for WebAssembly:

   ```bash
   git clone https://github.com/pintaildb/pintaildb.git
   cd pintaildb
   rustup target add wasm32-wasip1
   ```

2. Get the WASI SDK, beside the checkout:

   ```bash
   SDK=wasi-sdk-35.0-x86_64-linux    # on a Mac: wasi-sdk-35.0-arm64-macos or wasi-sdk-35.0-x86_64-macos
   curl -fL https://github.com/WebAssembly/wasi-sdk/releases/download/wasi-sdk-35/$SDK.tar.gz | tar xz -C ..
   export WASI_SDK_PATH=$(cd ../$SDK && pwd)
   ```

3. Build the module:

   ```bash
   export CC_wasm32_wasip1=$WASI_SDK_PATH/bin/clang
   export AR_wasm32_wasip1=$WASI_SDK_PATH/bin/llvm-ar
   export CFLAGS_wasm32_wasip1="--sysroot=$WASI_SDK_PATH/share/wasi-sysroot"
   export CARGO_PROFILE_RELEASE_DEBUG=0
   cargo build --release --target wasm32-wasip1 -p pintaildb-wasm -j 4
   ```

4. Take the names out of it, which makes it smaller, and put it beside the JavaScript files:

   ```bash
   $WASI_SDK_PATH/bin/llvm-strip -o crates/pintaildb-wasm/js/pintaildb.wasm \
     target/wasm32-wasip1/release/pintaildb_wasm.wasm
   ```

5. Try it. This serves the crate's folder:

   ```bash
   python3 -m http.server 8000 --directory crates/pintaildb-wasm
   ```

   Open <http://localhost:8000/test/browser.html>. The page runs its checks and says how each went.

To use it in your own page, copy the folder `crates/pintaildb-wasm/js` to your site. The module is large, so have your
server compress it, and send it as `application/wasm`, so that the browser compiles it while it loads.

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

The crate's [README](https://github.com/pintaildb/pintaildb/blob/main/crates/pintaildb-wasm/README.md) also shows
parameters, database files, reading back files that a query wrote, and results in the Arrow format.

## Limits

- Queries use one thread, and `memory_limit` is 2 GB. There are no temporary files, so a query that needs more memory
  fails.
- Files are in memory. They are gone when the page is closed, unless the page saves them.
- There are no [remote files](../data/remote.md): fetch a file in the page and register it. The other built-in
  extensions, such as Excel, Iceberg, full-text search and machine learning, are left out too, and so are the data
  generators of TPC-H and TPC-DS.
- Queries can nest less deep than elsewhere: about 30 function calls or brackets in one another in Chromium. Deeper ones
  give an error. So do `IMPORT DATABASE` and `COPY FROM` for tables with structs about 200 levels deep.
