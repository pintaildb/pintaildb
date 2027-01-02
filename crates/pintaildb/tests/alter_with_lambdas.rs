//! `ALTER TABLE ... USING` with a lambda whose parameter is a STRUCT.

use pintaildb::Database;

#[test]
fn a_field_of_a_lambda_parameter_is_no_column() {
    let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
    for sql in [
        "CREATE TABLE t (v STRUCT(a STRUCT(b INTEGER))[], w STRUCT(a INTEGER, b STRUCT(c INTEGER)[])[], k INTEGER)",
        "INSERT INTO t VALUES ([{'a': {'b': 7}}, {'a': {'b': 8}}], [{'a': 10, 'b': [{'c': 1}, {'c': 2}]}], 100)",
        "ALTER TABLE t ALTER v TYPE INTEGER[] USING list_transform(v, lambda k: k.a.b)",
        "ALTER TABLE t ALTER w TYPE INTEGER[][] USING list_transform(w, lambda x: list_transform(x.b, lambda y: y.c + x.a))",
    ] {
        connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    let result = connection
        .query("SELECT concat_ws(' ', v::VARCHAR, w::VARCHAR, k) FROM t")
        .unwrap();
    let row = result.try_value(0, 0).unwrap().try_to_string().unwrap();
    assert_eq!(row, "[7, 8] [[11, 12]] 100");
    let error = connection
        .query("ALTER TABLE t ALTER k TYPE INTEGER USING list_sum(list_transform(v, lambda x: x + z.a))")
        .unwrap_err();
    assert!(error.to_string().contains("does not contain column"), "{error}");
}
