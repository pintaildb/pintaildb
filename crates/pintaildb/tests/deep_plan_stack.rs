//! A deep plan is planned on a thread of the default 2 MiB stack: each level of the plan takes little of it when the
//! physical operators are made. A chain of 48 EXCEPTs (237 levels) overflowed it before; now 64 fit (96 don't yet).
//! A debug build's frames are several times larger, so it gets the 8 MiB of a main thread, where main overflowed at 32
//! and now 96 fit.

use pintaildb::Database;

fn chain(depth: usize) -> String {
    let mut sql = "SELECT 1".to_string();
    for value in 2..=depth {
        sql.push_str(&format!(" EXCEPT SELECT {value}"));
    }
    sql
}

#[test]
fn except_chain_plans_on_a_small_stack() {
    let database = Database::open_in_memory().unwrap();
    // the default stack of a Rust thread, which clients of the library run their queries on
    let stack = if cfg!(debug_assertions) { 8 << 20 } else { 2 << 20 };
    std::thread::Builder::new()
        .stack_size(stack)
        .spawn(move || {
            let mut connection = database.connect().unwrap();
            for depth in [48, 64] {
                let result = connection
                    .query(&chain(depth))
                    .unwrap_or_else(|e| panic!("{depth}: {e}"));
                assert_eq!(result.row_count(), 1, "{depth}");
                assert_eq!(result.value(0, 0).try_to_string().unwrap(), "1", "{depth}");
            }
        })
        .unwrap()
        .join()
        .unwrap();
}
