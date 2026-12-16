//! `ClientContext::Prepare` binds a statement with the connection's search path, as running it does: a table of the
//! schema `USE` or `SET schema` made current is found without its schema when preparing too.

use pintaildb::{Database, Value};

#[test]
fn prepare_finds_tables_of_the_current_schema() {
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    connection.query("CREATE SCHEMA s").unwrap();
    connection.query("CREATE TABLE s.raw AS SELECT 7 AS n").unwrap();
    for current in ["USE memory.s", "SET schema = 's'"] {
        connection.query("USE memory.main").unwrap();
        assert!(connection.prepare("SELECT n FROM raw").is_err(), "not in main");
        connection.query(current).unwrap();
        let statement = connection.prepare("SELECT n + $1 FROM raw").unwrap();
        let result = connection.execute(&statement, &[Value::integer(1)]).unwrap();
        assert_eq!(result.value(0, 0), Value::integer(8), "{current}");
    }
}
