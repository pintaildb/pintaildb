//! Files that the system makes as they are read.
#![cfg(target_os = "linux")]

use pintaildb::Database;

/// Such a file says that it has no bytes.
#[test]
fn read_text_reads_files_that_the_system_makes() {
    let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
    let result = connection
        .query("SELECT length(content) > 0 FROM read_text('/proc/self/status')")
        .unwrap();
    assert_eq!(result.try_value(0, 0).unwrap().try_to_string().unwrap(), "true");
}
