# pintaildb-parser

Parses PintailDB's SQL into a syntax tree. It also formats SQL, splits it into tokens for syntax highlighting, and
knows the keywords. It never runs a query and needs no database.

## Do you need this crate?

Use it on its own for tools that work with SQL text, such as formatters, linters and editors. To run SQL, use
[`pintaildb`](../pintaildb/), which includes it.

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
let error = parse_ast("SELEC 1").unwrap_err();
println!("{}", error.message);
```

### Format SQL

```rust
use pintaildb_parser::sql_formatter::{FormatterConfig, KeywordCase, format_sql};

let sql = format_sql("select city from sales where amount>10", &FormatterConfig::default());
assert!(sql.starts_with("SELECT"));

let lower = FormatterConfig { keyword_case: KeywordCase::Lower, ..Default::default() };
assert!(format_sql("SELECT 1", &lower).starts_with("select"));
```

### Colour SQL in an editor

Each token comes with its offset, its kind and its text:

```rust
for (offset, kind, text) in pintaildb_parser::highlight_tokens("SELECT city FROM sales") {
    println!("{offset} {kind} {text}");
}
```

### Check for a keyword

```rust
use pintaildb_parser::keywords;

assert!(keywords::is_reserved("select")); // needs quotes as a name
assert!(!keywords::is_keyword("city"));
```

## What's inside

| Module | What it does |
|---|---|
| `ast` | the syntax tree |
| `tokenizer` | splits SQL into tokens |
| `sql_formatter` | lays out SQL |
| `autocomplete` | suggests how to go on from unfinished SQL |
| `keywords` | the keywords, and which are reserved |

## Learn more

- [The SQL reference](https://pintaildb.github.io/pintaildb/sql/)
- [API documentation](https://docs.rs/pintaildb-parser)
- [`DESIGN.md`](DESIGN.md): how parsing works, how to add syntax, and what each file does
