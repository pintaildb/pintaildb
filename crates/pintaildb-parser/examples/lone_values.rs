//! Parses every statement of the sqllogictest corpus with and without the short way for values that stand alone (`5`,
//! `'text'`, `-5`, `DATE '2020-01-01'`), and fails if anything differs: the statements, the locations in them, the
//! errors and their positions, or the highlighting. Each statement is also cut off at two places, for more errors.
//!
//! `cargo run -p pintaildb-parser --example lone_values -- [../duckdb-pinned] [--threads N]`

use pintaildb_parser::ParserOptions;
use pintaildb_parser::matcher::IdentifierCase;
use sqllogictest::parser::{Record, parse_file};
use std::collections::BTreeSet;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};

/// The SQL of `records` as written, loops and placeholders included: both ways have to do the same with any text.
fn gather(records: &[Record], out: &mut BTreeSet<String>) {
    for record in records {
        match record {
            Record::Statement { sql, .. } | Record::Query { sql, .. } => {
                out.insert(sql.clone());
            }
            Record::Loop { body, .. } => gather(body, out),
            _ => {}
        }
    }
}

/// The start of `sql` up to `part` of 7 of it.
fn cut(sql: &str, part: usize) -> &str {
    let mut end = sql.len() * part / 7;
    while !sql.is_char_boundary(end) {
        end -= 1;
    }
    &sql[..end]
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let threads = args.iter().position(|a| a == "--threads").and_then(|i| args.get(i + 1));
    let threads: usize = threads.map_or(3, |n| n.parse().expect("a number of threads"));
    let root = args
        .first()
        .filter(|a| !a.starts_with("--"))
        .map_or("../duckdb-pinned", String::as_str);
    let root = Path::new(root).canonicalize().expect("a checkout with the corpus");
    let mut statements = BTreeSet::new();
    let mut files = 0;
    for file in sqllogictest::discover(&root, &[], true) {
        if let Ok(test) = parse_file(&file, &root) {
            gather(&test.records, &mut statements);
            files += 1;
        }
    }
    let statements: Vec<String> = statements.into_iter().collect();
    println!("{} different statements of {files} files", statements.len());
    assert!(!statements.is_empty(), "no statements in {}", root.display());
    let other = ParserOptions {
        max_expression_depth: 4,
        integer_division: true,
        regex_full_match: true,
        identifier_case: IdentifierCase::Lower,
    };
    let (next, compared, different) = (AtomicUsize::new(0), AtomicUsize::new(0), AtomicUsize::new(0));
    std::thread::scope(|scope| {
        for _ in 0..threads {
            scope.spawn(|| {
                while let Some(sql) = statements.get(next.fetch_add(1, Ordering::Relaxed)) {
                    let default = ParserOptions::default();
                    for (sql, options) in [
                        (sql.as_str(), &default),
                        (sql, &other),
                        (cut(sql, 4), &default),
                        (cut(sql, 6), &default),
                    ] {
                        compared.fetch_add(1, Ordering::Relaxed);
                        if let Err(difference) = pintaildb_parser::compare_lone_values(sql, options)
                            && different.fetch_add(1, Ordering::Relaxed) < 10
                        {
                            let difference: String = difference.chars().take(4000).collect();
                            println!("--- {sql}\n{difference}");
                        }
                    }
                }
            });
        }
    });
    let (compared, different) = (compared.into_inner(), different.into_inner());
    println!("{compared} texts compared, {different} differ");
    if different > 0 {
        std::process::exit(1);
    }
}
