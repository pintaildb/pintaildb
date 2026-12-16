//! The exported functions, called as C calls them.

use pintaildb_capi::appender::*;
use pintaildb_capi::database::*;
use pintaildb_capi::datetime::*;
use pintaildb_capi::helper::*;
use pintaildb_capi::logical_type::*;
use pintaildb_capi::prepared::*;
use pintaildb_capi::result::*;
use pintaildb_capi::value::*;
use pintaildb_capi::vector::*;
use pintaildb_capi::*;
use std::ffi::{CStr, CString, c_char};
use std::ptr::{null, null_mut};

fn text(ptr: *const c_char) -> String {
    assert!(!ptr.is_null());
    // SAFETY: the library returned a NUL-terminated string.
    unsafe { CStr::from_ptr(ptr) }.to_str().unwrap().to_string()
}

/// A database and a connection to it, closed when dropped.
struct Db {
    db: pintaildb_database,
    con: pintaildb_connection,
}

impl Db {
    fn open() -> Self {
        let mut db = null_mut();
        let mut con = null_mut();
        // SAFETY: valid out-pointers.
        unsafe {
            assert_eq!(pintaildb_open(null(), &mut db), PintailDBSuccess);
            assert_eq!(pintaildb_connect(db, &mut con), PintailDBSuccess);
        }
        Self { db, con }
    }

    fn query(&self, sql: &str) -> (pintaildb_state, pintaildb_result) {
        let sql = CString::new(sql).unwrap();
        let mut result = pintaildb_result::zeroed();
        // SAFETY: a live connection, a C string and an out-pointer.
        let state = unsafe { pintaildb_query(self.con, sql.as_ptr(), &mut result) };
        (state, result)
    }

    fn ok(&self, sql: &str) {
        let (state, mut result) = self.query(sql);
        // SAFETY: the result the query wrote.
        unsafe {
            if state != PintailDBSuccess {
                panic!("{sql}: {}", text(pintaildb_result_error(&mut result)));
            }
            pintaildb_destroy_result(&mut result);
        }
    }
}

impl Drop for Db {
    fn drop(&mut self) {
        // SAFETY: the handles `open` made.
        unsafe {
            pintaildb_disconnect(&mut self.con);
            pintaildb_close(&mut self.db);
        }
    }
}

#[test]
fn queries_and_the_deprecated_result() {
    let db = Db::open();
    db.ok("CREATE TABLE t (i INTEGER, s VARCHAR, d DECIMAL(9, 2))");
    let (state, mut result) = db.query("INSERT INTO t VALUES (1, 'one', 1.5), (NULL, 'two', NULL), (3, NULL, -2.25)");
    assert_eq!(state, PintailDBSuccess);
    // SAFETY: the results the queries wrote.
    unsafe {
        assert_eq!(pintaildb_rows_changed(&mut result), 3);
        assert_eq!(pintaildb_result_return_type(result), PINTAILDB_RESULT_TYPE_CHANGED_ROWS);
        assert_eq!(pintaildb_result_statement_type(result), PINTAILDB_STATEMENT_TYPE_INSERT);
        pintaildb_destroy_result(&mut result);

        let (state, mut result) = db.query("SELECT i, s, d FROM t ORDER BY i NULLS FIRST");
        assert_eq!(state, PintailDBSuccess);
        assert_eq!(pintaildb_column_count(&mut result), 3);
        assert_eq!(pintaildb_row_count(&mut result), 3);
        assert_eq!(text(pintaildb_column_name(&mut result, 1)), "s");
        assert!(pintaildb_column_name(&mut result, 3).is_null());
        assert_eq!(pintaildb_column_type(&mut result, 2), PINTAILDB_TYPE_DECIMAL);
        assert!(pintaildb_value_is_null(&mut result, 0, 0));
        assert_eq!(pintaildb_value_int32(&mut result, 0, 1), 1);
        assert_eq!(pintaildb_value_int64(&mut result, 0, 2), 3);
        let s = pintaildb_value_varchar(&mut result, 1, 1);
        assert_eq!(text(s), "one");
        pintaildb_free(s.cast());
        assert!(pintaildb_value_varchar(&mut result, 1, 2).is_null());
        assert_eq!(pintaildb_value_double(&mut result, 2, 2), -2.25);
        // decimals round to integers as a cast does
        assert_eq!(pintaildb_value_int8(&mut result, 2, 2), -2);
        let decimal = pintaildb_value_decimal(&mut result, 2, 1);
        assert_eq!((decimal.width, decimal.scale, decimal.value.to_i128()), (9, 2, 150));
        let data = pintaildb_column_data(&mut result, 0).cast::<i32>();
        assert_eq!(*data.add(2), 3);
        let nulls = pintaildb_nullmask_data(&mut result, 0);
        assert!(*nulls && !*nulls.add(1));
        // the chunks are not for a result read the deprecated way
        assert!(pintaildb_result_get_chunk(result, 0).is_null());
        pintaildb_destroy_result(&mut result);

        let (state, mut result) = db.query("SELECT * FROM missing");
        assert_eq!(state, PintailDBError);
        assert!(text(pintaildb_result_error(&mut result)).starts_with("Catalog Error: "));
        assert_eq!(pintaildb_result_error_type(&mut result), PINTAILDB_ERROR_CATALOG);
        pintaildb_destroy_result(&mut result);
        // NULL handles
        assert_eq!(pintaildb_column_count(null_mut()), 0);
        assert!(pintaildb_result_error(null_mut()).is_null());
    }
}

#[test]
fn chunks_and_vectors() {
    let db = Db::open();
    let (state, mut result) = db.query("SELECT i, 'row ' || i AS s, [i, i + 1] AS l FROM range(3000) t(i)");
    assert_eq!(state, PintailDBSuccess);
    // SAFETY: the result the query wrote, and the chunks and vectors it gives.
    unsafe {
        let mut rows = 0;
        let mut chunks = 0;
        loop {
            let mut chunk = pintaildb_fetch_chunk(result);
            if chunk.is_null() {
                break;
            }
            chunks += 1;
            let size = pintaildb_data_chunk_get_size(chunk) as usize;
            let ints = pintaildb_vector_get_data(pintaildb_data_chunk_get_vector(chunk, 0)).cast::<i64>();
            let strings =
                pintaildb_vector_get_data(pintaildb_data_chunk_get_vector(chunk, 1)).cast::<pintaildb_string_t>();
            let list = pintaildb_data_chunk_get_vector(chunk, 2);
            let entries = pintaildb_vector_get_data(list).cast::<pintaildb_list_entry>();
            let child = pintaildb_vector_get_data(pintaildb_list_vector_get_child(list)).cast::<i64>();
            for row in 0..size {
                let i = *ints.add(row);
                assert_eq!(i as usize, rows + row);
                let string = strings.add(row);
                let length = pintaildb_string_t_length(*string) as usize;
                let bytes = std::slice::from_raw_parts(pintaildb_string_t_data(string).cast::<u8>(), length);
                assert_eq!(bytes, format!("row {i}").as_bytes());
                let entry = *entries.add(row);
                assert_eq!(entry.length, 2);
                assert_eq!(*child.add(entry.offset as usize + 1), i + 1);
            }
            rows += size;
            pintaildb_destroy_data_chunk(&mut chunk);
        }
        assert_eq!((rows, chunks), (3000, 2));
        // the deprecated functions are not for a result read a chunk at a time
        assert!(pintaildb_column_data(&mut result, 0).is_null());
        pintaildb_destroy_result(&mut result);

        // a chunk made in C, with a NULL
        let mut ty = pintaildb_create_logical_type(PINTAILDB_TYPE_INTEGER);
        let mut chunk = pintaildb_create_data_chunk(&mut ty, 1);
        let vector = pintaildb_data_chunk_get_vector(chunk, 0);
        assert!(pintaildb_vector_get_validity(vector).is_null());
        pintaildb_vector_ensure_validity_writable(vector);
        let validity = pintaildb_vector_get_validity(vector);
        pintaildb_validity_set_row_invalid(validity, 1);
        assert!(!pintaildb_validity_row_is_valid(validity, 1) && pintaildb_validity_row_is_valid(validity, 0));
        *pintaildb_vector_get_data(vector).cast::<i32>() = 7;
        pintaildb_data_chunk_set_size(chunk, 2);
        assert_eq!(pintaildb_data_chunk_get_size(chunk), 2);
        pintaildb_destroy_data_chunk(&mut chunk);
        pintaildb_destroy_logical_type(&mut ty);
    }
}

#[test]
fn prepared_statements() {
    let db = Db::open();
    db.ok("CREATE TABLE t AS SELECT i FROM range(10) r(i)");
    let mut stmt = null_mut();
    let sql = CString::new("SELECT count(*) FROM t WHERE i >= $low AND i < $high").unwrap();
    // SAFETY: the statement `pintaildb_prepare` makes, and the results it gives.
    unsafe {
        assert_eq!(pintaildb_prepare(db.con, sql.as_ptr(), &mut stmt), PintailDBSuccess);
        assert_eq!(pintaildb_nparams(stmt), 2);
        let name = pintaildb_parameter_name(stmt, 2);
        assert_eq!(text(name), "high");
        pintaildb_free(name.cast_mut().cast());
        let mut index = 0;
        let high = CString::new("HIGH").unwrap();
        assert_eq!(
            pintaildb_bind_parameter_index(stmt, &mut index, high.as_ptr()),
            PintailDBSuccess
        );
        assert_eq!(index, 2);
        assert_eq!(pintaildb_bind_int32(stmt, 1, 3), PintailDBSuccess);
        assert_eq!(pintaildb_bind_int64(stmt, 2, 7), PintailDBSuccess);
        assert_eq!(pintaildb_bind_int64(stmt, 3, 7), PintailDBError);
        assert!(text(pintaildb_prepare_error(stmt)).contains("Can not bind to parameter number 3"));
        let mut result = pintaildb_result::zeroed();
        assert_eq!(pintaildb_execute_prepared(stmt, &mut result), PintailDBSuccess);
        assert_eq!(pintaildb_value_int64(&mut result, 0, 0), 4);
        pintaildb_destroy_result(&mut result);
        assert_eq!(pintaildb_prepared_statement_type(stmt), PINTAILDB_STATEMENT_TYPE_SELECT);
        pintaildb_destroy_prepare(&mut stmt);
        assert!(stmt.is_null());

        let bad = CString::new("SELECT * FROM nope").unwrap();
        assert_eq!(pintaildb_prepare(db.con, bad.as_ptr(), &mut stmt), PintailDBError);
        assert!(text(pintaildb_prepare_error(stmt)).contains("nope"));
        pintaildb_destroy_prepare(&mut stmt);
    }
}

#[test]
fn appenders() {
    let db = Db::open();
    db.ok("CREATE TABLE t (i INTEGER, s VARCHAR, d DOUBLE DEFAULT 2.5)");
    let mut appender = null_mut();
    let table = CString::new("t").unwrap();
    // SAFETY: the appender `pintaildb_appender_create` makes.
    unsafe {
        assert_eq!(
            pintaildb_appender_create(db.con, null(), table.as_ptr(), &mut appender),
            PintailDBSuccess
        );
        assert_eq!(pintaildb_appender_column_count(appender), 3);
        for i in 0..5000 {
            let s = CString::new(format!("v{i}")).unwrap();
            assert_eq!(pintaildb_append_int32(appender, i), PintailDBSuccess);
            assert_eq!(pintaildb_append_varchar(appender, s.as_ptr()), PintailDBSuccess);
            assert_eq!(pintaildb_append_default(appender), PintailDBSuccess);
            assert_eq!(pintaildb_appender_end_row(appender), PintailDBSuccess);
        }
        assert_eq!(pintaildb_append_int64(appender, 1), PintailDBSuccess);
        assert_eq!(pintaildb_appender_end_row(appender), PintailDBError);
        assert_eq!(
            text(pintaildb_appender_error(appender)),
            "Call to EndRow before all columns have been appended to!"
        );
        assert_eq!(pintaildb_append_null(appender), PintailDBSuccess);
        assert_eq!(pintaildb_append_double(appender, 1.0), PintailDBSuccess);
        assert_eq!(pintaildb_append_null(appender), PintailDBError);
        assert_eq!(text(pintaildb_appender_error(appender)), "Too many appends for chunk!");
        assert_eq!(pintaildb_appender_end_row(appender), PintailDBSuccess);
        assert_eq!(pintaildb_appender_destroy(&mut appender), PintailDBSuccess);
    }
    let (_, mut result) = db.query("SELECT count(*), sum(i), sum(d), count(s) FROM t");
    // SAFETY: the result the query wrote.
    unsafe {
        assert_eq!(pintaildb_value_int64(&mut result, 0, 0), 5001);
        assert_eq!(pintaildb_value_int64(&mut result, 1, 0), 12_497_501);
        assert_eq!(pintaildb_value_double(&mut result, 2, 0), 12_501.0);
        assert_eq!(pintaildb_value_int64(&mut result, 3, 0), 5000);
        pintaildb_destroy_result(&mut result);
        let missing = CString::new("missing").unwrap();
        assert_eq!(
            pintaildb_appender_create(db.con, null(), missing.as_ptr(), &mut appender),
            PintailDBError
        );
        assert!(!pintaildb_appender_error(appender).is_null());
        pintaildb_appender_destroy(&mut appender);
    }
}

#[test]
fn values_types_and_dates() {
    // SAFETY: the values and types the library makes.
    unsafe {
        let mut value = pintaildb_create_int64(-42);
        assert_eq!(pintaildb_get_int32(value), -42);
        assert_eq!(pintaildb_get_uint8(value), 0);
        let s = pintaildb_get_varchar(value);
        assert_eq!(text(s), "-42");
        pintaildb_free(s.cast());
        assert_eq!(
            pintaildb_get_type_id(pintaildb_get_value_type(value)),
            PINTAILDB_TYPE_BIGINT
        );
        pintaildb_destroy_value(&mut value);

        let mut child = pintaildb_create_logical_type(PINTAILDB_TYPE_VARCHAR);
        let mut list = pintaildb_create_list_type(child);
        assert_eq!(pintaildb_get_type_id(list), PINTAILDB_TYPE_LIST);
        let mut list_child = pintaildb_list_type_child_type(list);
        assert_eq!(pintaildb_get_type_id(list_child), PINTAILDB_TYPE_VARCHAR);
        let mut decimal = pintaildb_create_decimal_type(18, 3);
        assert_eq!(
            (pintaildb_decimal_width(decimal), pintaildb_decimal_scale(decimal)),
            (18, 3)
        );
        assert_eq!(pintaildb_decimal_internal_type(decimal), PINTAILDB_TYPE_BIGINT);
        assert!(pintaildb_create_decimal_type(40, 3).is_null());
        for ty in [&mut child, &mut list, &mut list_child, &mut decimal] {
            pintaildb_destroy_logical_type(ty);
        }

        let date = pintaildb_to_date(pintaildb_date_struct {
            year: 2024,
            month: 2,
            day: 29,
        });
        assert_eq!(date.days, 19782);
        assert_eq!(
            pintaildb_from_date(date),
            pintaildb_date_struct {
                year: 2024,
                month: 2,
                day: 29
            }
        );
        assert_eq!(
            pintaildb_to_date(pintaildb_date_struct {
                year: 2023,
                month: 2,
                day: 29
            })
            .days,
            0
        );
        let time = pintaildb_from_time(pintaildb_time { micros: 3_723_000_004 });
        assert_eq!((time.hour, time.min, time.sec, time.micros), (1, 2, 3, 4));
        assert_eq!(pintaildb_hugeint_to_double(pintaildb_double_to_hugeint(-1e20)), -1e20);
        let d = pintaildb_double_to_decimal(12.345, 9, 2);
        assert_eq!(d.value.to_i128(), 1235);
        assert_eq!(pintaildb_decimal_to_double(d), 12.35);
    }
    assert_eq!(pintaildb_vector_size(), 2048);
    assert!(text(pintaildb_library_version()).starts_with('v'));
    assert!(pintaildb_config_count() > 0);
}
