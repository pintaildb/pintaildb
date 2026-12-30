//! A trial: runs the SQL statements given as arguments in a database in memory, and prints their rows. Built for
//! `wasm32-wasip1`, and run with `run.mjs`.

use pintaildb_common::Result;
use pintaildb_database::{ClientContext, DatabaseInstance};

/// Runs each statement, printing its rows or its error: how many failed.
fn run(statements: &[String]) -> usize {
    let mut con = ClientContext::new(DatabaseInstance::new());
    let mut failed = 0;
    for sql in statements {
        println!("> {sql}");
        if let Err(error) = print(&mut con, sql) {
            failed += 1;
            println!("  {error}");
        }
    }
    failed
}

fn print(con: &mut ClientContext, sql: &str) -> Result<()> {
    let result = con.query(sql)?;
    println!("  {}", result.names.join(" | "));
    for row in 0..result.row_count() {
        let values: Result<Vec<String>> = (0..result.names.len())
            .map(|column| result.value(column, row).try_to_string())
            .collect();
        println!("  {}", values?.join(" | "));
    }
    Ok(())
}

fn main() {
    let mut statements: Vec<String> = std::env::args().skip(1).collect();
    if statements.is_empty() {
        statements.push("SELECT 42 AS answer".to_string());
    }
    if run(&statements) > 0 {
        std::process::exit(1);
    }
}
