//! `memory_limit` covers the parser, also of the statements that `query()` reads.

use pintaildb_common::ErrorKind;
use pintaildb_main::{ClientContext, DatabaseInstance};

#[test]
fn a_statement_too_large_for_the_limit_is_refused() {
    let mut connection = ClientContext::new(DatabaseInstance::new());
    connection
        .query("SET VARIABLE big = 'SELECT [' || repeat('1,', 100000) || '1]'")
        .unwrap();
    connection.query("SET memory_limit = '16MB'").unwrap();
    let large = format!("SELECT [{}1]", "1,".repeat(100_000));
    for sql in [large.as_str(), "SELECT * FROM query(getvariable('big'))"] {
        let error = connection.query(sql).unwrap_err();
        assert_eq!(error.kind, ErrorKind::OutOfMemory, "{}", error.message);
    }
    // a tiny limit still lets the statement that raises it be read
    connection.query("SET memory_limit = '1KB'").unwrap();
    connection.query("RESET memory_limit").unwrap();
    connection.query(&large).unwrap();
}
