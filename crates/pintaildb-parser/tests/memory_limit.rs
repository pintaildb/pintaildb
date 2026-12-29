//! The parse trees of one call are held to `ParserOptions::max_memory`.

use pintaildb_common::ErrorKind;
use pintaildb_parser::{ParserOptions, parse_ast_with};

fn options(max_memory: usize) -> ParserOptions {
    ParserOptions {
        max_memory,
        ..Default::default()
    }
}

fn list_of(items: usize) -> String {
    format!("SELECT [{}1]", "1,".repeat(items))
}

#[test]
fn a_statement_with_trees_over_the_limit_is_refused() {
    let error = parse_ast_with(&list_of(100_000), &options(16 << 20)).unwrap_err();
    assert_eq!(error.kind, ErrorKind::OutOfMemory);
    assert!(
        error
            .message
            .starts_with("While parsing SQL: failed to allocate data of size "),
        "{}",
        error.message
    );
}

#[test]
fn what_fits_is_parsed_and_earlier_calls_do_not_count() {
    let statement = list_of(500);
    // the parser threads are reused: the trees of one call must not count against the next
    for _ in 0..40 {
        parse_ast_with(&statement, &options(16 << 20)).unwrap();
    }
    // nor the statements before it in the same call, as long as all of them together fit
    let script = vec![statement; 4].join(";");
    assert_eq!(parse_ast_with(&script, &options(16 << 20)).unwrap().len(), 4);
}
