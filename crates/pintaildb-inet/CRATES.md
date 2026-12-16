# pintaildb-inet

Adds the `INET` type for IPv4 and IPv6 addresses and networks, and functions that escape HTML. It is part of
[PintailDB](https://crates.io/crates/pintaildb), an analytical SQL database that runs inside your program. PintailDB
is a Rust port of [DuckDB](https://duckdb.org).

## Do I need this crate?

Usually not. It is built into `pintaildb`, so this is all you need:

```bash
cargo add pintaildb
```

## What it adds

| SQL | Result |
|---|---|
| `host(inet)`, `family(inet)` | the address as text; `4` or `6` |
| `network(inet)`, `netmask(inet)`, `broadcast(inet)` | the parts of its network |
| `inet + n`, `inet - n` | the address `n` further on or back |
| `a <<= b`, `a >>= b` | whether `a` is within `b`, or contains it |
| `html_escape(text)`, `html_unescape(text)` | text with HTML's special characters escaped, or back |

## Example

```rust
use pintaildb::{Database, Result, Value};

fn main() -> Result<()> {
    let mut con = Database::open_in_memory()?.connect()?;
    let result = con.query("SELECT '10.1.2.3'::INET <<= '10.0.0.0/8'::INET AS is_private")?;
    assert_eq!(result.value(0, 0), Value::boolean(true));
    Ok(())
}
```

## Project status

PintailDB is in beta, and its 0.x versions may still change. It needs Rust 1.95 or later.

## Where it comes from

PintailDB is a Rust port of [DuckDB](https://duckdb.org) and keeps its SQL dialect and file format. DuckDB's code is
used under its MIT licence. PintailDB is not affiliated with or endorsed by DuckDB Labs or the DuckDB Foundation.

## Links

- [IP addresses](https://pintaildb.github.io/pintaildb/extensions/built-in/#ip-addresses-inet)
- [The `pintaildb` crate](https://crates.io/crates/pintaildb)
- [API documentation](https://docs.rs/pintaildb-inet)
- [Source code](https://github.com/pintaildb/pintaildb)
- [Report a problem](https://github.com/pintaildb/pintaildb/issues)

Released under the [MIT licence](https://github.com/pintaildb/pintaildb/blob/main/LICENSE).
