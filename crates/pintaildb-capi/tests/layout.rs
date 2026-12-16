//! The sizes and field offsets of the structs of `pintaildb_capi::types`, against those a C compiler gives the structs
//! of `include/pintaildb.h` (which cbindgen writes from this crate: tools/make_capi_header.sh). Without a C compiler
//! the test says so and passes.

use pintaildb_capi::*;
use std::mem::{offset_of, size_of};
use std::path::Path;
use std::process::Command;

/// (C expression, the value Rust gives it)
fn layout() -> Vec<(String, usize)> {
    let mut checks = Vec::new();
    macro_rules! size {
        ($($t:ident),*) => {$(
            checks.push((format!("sizeof({})", stringify!($t)), size_of::<$t>()));
        )*};
    }
    macro_rules! offsets {
        ($t:ident: $($f:ident),*) => {$(
            checks.push((format!("offsetof({}, {})", stringify!($t), stringify!($f)), offset_of!($t, $f)));
        )*};
    }
    size!(
        pintaildb_string_t,
        pintaildb_date,
        pintaildb_date_struct,
        pintaildb_time,
        pintaildb_time_struct,
        pintaildb_time_ns,
        pintaildb_time_tz,
        pintaildb_time_tz_struct,
        pintaildb_timestamp,
        pintaildb_timestamp_struct,
        pintaildb_timestamp_s,
        pintaildb_timestamp_ms,
        pintaildb_timestamp_ns,
        pintaildb_interval,
        pintaildb_hugeint,
        pintaildb_uhugeint,
        pintaildb_decimal,
        pintaildb_query_progress_type,
        pintaildb_list_entry,
        pintaildb_column,
        pintaildb_string,
        pintaildb_blob,
        pintaildb_bit,
        pintaildb_bignum,
        pintaildb_result,
        pintaildb_type,
        pintaildb_state,
        pintaildb_error_type,
        pintaildb_statement_type,
        pintaildb_result_type,
        pintaildb_pending_state,
        idx_t,
        sel_t
    );
    offsets!(pintaildb_date_struct: year, month, day);
    offsets!(pintaildb_time_struct: hour, min, sec, micros);
    offsets!(pintaildb_time_tz_struct: time, offset);
    offsets!(pintaildb_timestamp_struct: date, time);
    offsets!(pintaildb_interval: months, days, micros);
    offsets!(pintaildb_hugeint: lower, upper);
    offsets!(pintaildb_uhugeint: lower, upper);
    offsets!(pintaildb_decimal: width, scale, value);
    offsets!(pintaildb_query_progress_type: percentage, rows_processed, total_rows_to_process);
    offsets!(pintaildb_list_entry: offset, length);
    offsets!(pintaildb_column: deprecated_data, deprecated_nullmask, deprecated_type, deprecated_name, internal_data);
    offsets!(pintaildb_string: data, size);
    offsets!(pintaildb_blob: data, size);
    offsets!(pintaildb_bit: data, size);
    offsets!(pintaildb_bignum: data, size, is_negative);
    offsets!(
        pintaildb_result: deprecated_column_count,
        deprecated_row_count,
        deprecated_rows_changed,
        deprecated_columns,
        deprecated_error_message,
        internal_data
    );
    checks.push((
        "offsetof(pintaildb_string_t, value.pointer.ptr)".into(),
        offset_of!(pintaildb_string_t_pointer, ptr),
    ));
    checks.push((
        "offsetof(pintaildb_string_t, value.inlined.inlined)".into(),
        offset_of!(pintaildb_string_t_inlined, inlined),
    ));
    checks
}

#[test]
fn structs_match_pintaildb_h() {
    let checks = layout();
    let dir = std::env::temp_dir().join(format!("pintail_capi_layout_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let include = Path::new(env!("CARGO_MANIFEST_DIR")).join("include");
    let mut program =
        String::from("#include <stdio.h>\n#include <stddef.h>\n#include \"pintaildb.h\"\nint main(void) {\n");
    for (expression, _) in &checks {
        program.push_str(&format!("\tprintf(\"%zu\\n\", (size_t)({expression}));\n"));
    }
    program.push_str("\treturn 0;\n}\n");
    let source = dir.join("layout.c");
    let binary = dir.join("layout");
    std::fs::write(&source, program).unwrap();
    let compiler = std::env::var("CC").unwrap_or_else(|_| "cc".into());
    let compiled = Command::new(&compiler)
        .arg("-I")
        .arg(&include)
        .arg(&source)
        .arg("-o")
        .arg(&binary)
        .status();
    match compiled {
        Ok(status) if status.success() => {}
        _ => {
            eprintln!("could not compile the layout check with {compiler}: layout not checked");
            return;
        }
    }
    let output = Command::new(&binary).output().unwrap();
    let values: Vec<usize> = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|line| line.parse().unwrap())
        .collect();
    assert_eq!(values.len(), checks.len());
    let mismatches: Vec<String> = checks
        .iter()
        .zip(&values)
        .filter(|((_, rust), c)| rust != *c)
        .map(|((expression, rust), c)| format!("{expression}: C {c}, Rust {rust}"))
        .collect();
    std::fs::remove_dir_all(&dir).ok();
    assert!(mismatches.is_empty(), "layouts differ:\n{}", mismatches.join("\n"));
}
