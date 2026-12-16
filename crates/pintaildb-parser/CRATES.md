# pintaildb-parser

Parses DuckDB's SQL dialect into a syntax tree, and formats SQL. It is part of
[PintailDB](https://crates.io/crates/pintaildb), an analytical SQL database that runs inside your program. PintailDB
is a Rust port of [DuckDB](https://duckdb.org).

## When to use it

Use it on its own for tools that work with SQL text, such as formatters, linters and editors. To run SQL, use
[`pintaildb`](https://crates.io/crates/pintaildb), which includes it.

```bash
cargo add pintaildb-parser
```

## Examples

### Parse SQL

```rust
use pintaildb_parser::{ast::Statement, parse_ast};

let statements = parse_ast("SELECT city, sum(amount) FROM sales GROUP BY city; DROP TABLE sales").unwrap();
assert_eq!(statements.len(), 2);
assert!(matches!(statements[0], Statement::Select(_)));

// A mistake is an error with a message
assert!(parse_ast("SELEC 1").is_err());
```

### Format SQL

```rust
use pintaildb_parser::sql_formatter::{FormatterConfig, format_sql};

let sql = format_sql("select city from sales where amount>10", &FormatterConfig::default());
assert!(sql.starts_with("SELECT"));
```

## What's inside

| Module | What it does |
|---|---|
| `ast` | The syntax tree |
| `tokenizer` | Splits SQL into tokens, also for syntax highlighting |
| `sql_formatter` | Lays out SQL |
| `autocomplete` | Suggests how to go on from unfinished SQL |
| `keywords` | The keywords, and which are reserved |

## Project status

PintailDB is in beta, and its 0.x versions may still change. It needs Rust 1.95 or later.

## Where it comes from

PintailDB is a Rust port of [DuckDB](https://duckdb.org) and keeps its SQL dialect and file format. DuckDB's code is
used under its MIT licence. PintailDB is not affiliated with or endorsed by DuckDB Labs or the DuckDB Foundation.

## Links

- [SQL reference](https://pintaildb.github.io/pintaildb/sql/)
- [The `pintaildb` crate](https://crates.io/crates/pintaildb)
- [API documentation](https://docs.rs/pintaildb-parser)
- [Source code](https://github.com/pintaildb/pintaildb)
- [Report a problem](https://github.com/pintaildb/pintaildb/issues)

Released under the [MIT licence](https://github.com/pintaildb/pintaildb/blob/main/LICENSE).
