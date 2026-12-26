# pintaildb-inet

Adds the `INET` type for IPv4 and IPv6 addresses and networks to PintailDB, and functions that escape HTML.

## Do you need this crate?

Usually not: it is built into [`pintaildb`](../pintaildb/), the shell and the Python package. There is nothing to
install or load.

## What it adds

| SQL | Result |
|---|---|
| `host(inet)`, `family(inet)` | the address as text; `4` or `6` |
| `network(inet)`, `netmask(inet)`, `broadcast(inet)` | the parts of its network |
| `inet + n`, `inet - n` | the address `n` further on or back |
| `a <<= b`, `a >>= b` | whether `a` is within `b`, or contains it |
| `html_escape(text)`, `html_unescape(text)` | text with HTML's special characters escaped, or back |

## Examples

### In SQL

```sql
CREATE TABLE visits (address INET, page VARCHAR);
INSERT INTO visits VALUES ('10.1.2.3', '/home'), ('8.8.8.8', '/docs'), ('2001:db8::1', '/home');

-- Only visits from the private network
SELECT * FROM visits WHERE address <<= '10.0.0.0/8'::INET;

SELECT network('192.168.1.5/24'::INET);  -- 192.168.1.0/24
SELECT html_escape('<b>Fish & Chips</b>');  -- &lt;b&gt;Fish &amp; Chips&lt;/b&gt;
```

### In Rust

```rust
use pintaildb::{Database, Result, Value};

fn main() -> Result<()> {
    let mut con = Database::open_in_memory()?.connect()?;
    let result = con.query("SELECT '10.1.2.3'::INET <<= '10.0.0.0/8'::INET AS is_private")?;
    assert_eq!(result.value(0, 0), Value::boolean(true));
    Ok(())
}
```

## Learn more

- [IP addresses in the manual](https://pintaildb.github.io/pintaildb/extensions/built-in/#ip-addresses-inet)
- [`DESIGN.md`](DESIGN.md): how addresses are stored, and what each file does
