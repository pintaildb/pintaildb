# pintaildb-gpu

Runs parts of PintailDB's queries on a GPU that shares its memory with the processor: Metal on Apple silicon, Vulkan on
Linux and Windows. It is experimental. On Apple silicon it is on by default, elsewhere off.

## Do you need this crate?

Usually not: it is built into [`pintaildb`](../pintaildb/), the shell and the Python package, where a setting turns it
on and off. Its Rust interface is for PintailDB's engine and may change with every version.

## Examples

### In SQL

```sql
SET gpu = 'auto';
SELECT city, sum(amount) FROM sales GROUP BY city;
```

| `gpu` | What it does |
|---|---|
| `'off'` | never uses the GPU; the default on Linux, Windows and Intel Macs |
| `'auto'` | on Apple silicon, runs large aggregates over a table in a database file on the GPU where that should be faster; the default there |
| `'force'` | uses the GPU wherever it can, to try it out; the only way to use it on Linux and Windows |

### In Rust

```rust,no_run
use pintaildb::{Database, Result};

fn main() -> Result<()> {
    let mut con = Database::open("shop.db", false)?.connect()?;
    con.query("SET gpu = 'auto'")?;
    con.query("SELECT city, sum(amount) FROM sales GROUP BY city")?;
    Ok(())
}
```

### Which GPU is there?

```rust,no_run
use pintaildb_gpu::device::Gpu;

match Gpu::get() {
    Some(gpu) => println!("{}", gpu.name()),
    None => println!("no GPU: {}", Gpu::open_error().unwrap_or("not supported here")),
}
```

## Learn more

- [`docs/GPU_DESIGN.md`](../../docs/GPU_DESIGN.md): the design and its measurements
- [`DESIGN.md`](DESIGN.md): what each file does
