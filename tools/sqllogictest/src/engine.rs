//! The database interface the runner drives. One implementation wraps pintail; the optional
//! `reference` feature adds one backed by the C++ baseline library.

use std::path::Path;

/// The result-column categories the comparison logic cares about (see `CompareValues` in
/// cpp-baseline/test/sqlite/result_helper.cpp).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColumnType {
    Boolean,
    /// TINYINT .. UHUGEINT
    Integer,
    Float,
    Double,
    Decimal {
        scale: u8,
    },
    Other,
}

impl ColumnType {
    pub fn is_numeric(self) -> bool {
        matches!(self, Self::Integer | Self::Float | Self::Double | Self::Decimal { .. })
    }
}

/// A materialized result. Each cell holds the value cast to VARCHAR, or `None` for NULL.
#[derive(Debug, Clone, Default)]
pub struct QueryOutput {
    pub names: Vec<String>,
    pub types: Vec<ColumnType>,
    pub rows: Vec<Vec<Option<String>>>,
}

impl QueryOutput {
    pub fn column_count(&self) -> usize {
        self.types.len()
    }

    pub fn row_count(&self) -> usize {
        self.rows.len()
    }
}

pub trait Engine: Send + Sync {
    fn name(&self) -> &str;

    /// Whose names the engine knows the baseline's functions and messages by (pintail renamed them).
    fn names(&self) -> crate::parser::Names {
        crate::parser::Names::Pintail
    }

    /// Opens a database; `None` means in-memory.
    fn open(&self, path: Option<&Path>, read_only: bool) -> Result<Box<dyn Database>, String>;

    /// [`Engine::open`], with the storage version a new file is written in (`load <path> readwrite
    /// <version>`). Engines that can't choose it open the database as usual.
    fn open_with_version(
        &self,
        path: Option<&Path>,
        read_only: bool,
        version: Option<&str>,
    ) -> Result<Box<dyn Database>, String> {
        let _ = version;
        self.open(path, read_only)
    }
}

pub trait Database: Send + Sync {
    fn connect(&self) -> Result<Box<dyn Connection>, String>;
}

pub trait Connection: Send {
    /// Runs one or more `;`-separated statements and returns the last result. The error string
    /// must be rendered like the C++ baseline's `ErrorData::Message()`, e.g. `Binder Error: ...`.
    fn query(&mut self, sql: &str) -> Result<QueryOutput, String>;

    /// [`Connection::query`], with how long the engine took to run it (not counting turning the
    /// values into text): what a benchmark times.
    fn query_timed(&mut self, sql: &str) -> Result<(QueryOutput, std::time::Duration), String> {
        let started = std::time::Instant::now();
        let output = self.query(sql)?;
        Ok((output, started.elapsed()))
    }

    /// Handles `require <extension>`; returns whether the extension is available.
    fn load_extension(&mut self, name: &str) -> bool {
        self.query(&format!("LOAD {name}")).is_ok()
    }
}

/// The engine under development.
pub struct PintailEngine;

impl Engine for PintailEngine {
    fn name(&self) -> &str {
        "pintail"
    }

    fn open(&self, path: Option<&Path>, read_only: bool) -> Result<Box<dyn Database>, String> {
        let db = match path {
            Some(path) => pintaildb::Database::open(path, read_only),
            None => pintaildb::Database::open_in_memory(),
        };
        Ok(Box::new(PintailDatabase(db.map_err(|e| e.to_string())?)))
    }

    fn open_with_version(
        &self,
        path: Option<&Path>,
        read_only: bool,
        version: Option<&str>,
    ) -> Result<Box<dyn Database>, String> {
        match (path, version) {
            (Some(path), Some(version)) => {
                let db = pintaildb::Database::open_with_storage_version(path, read_only, version);
                Ok(Box::new(PintailDatabase(db.map_err(|e| e.to_string())?)))
            }
            _ => self.open(path, read_only),
        }
    }
}

struct PintailDatabase(pintaildb::Database);

impl Database for PintailDatabase {
    fn connect(&self) -> Result<Box<dyn Connection>, String> {
        Ok(Box::new(PintailConnection(
            self.0.connect().map_err(|e| e.to_string())?,
        )))
    }
}

struct PintailConnection(pintaildb::Connection);

/// `PINTAILDB_SLT_PARSED=1`: every statement is parsed first and run with `Connection::query_statement`, which checks
/// that running the parsed form gives what running the text does.
fn via_parsed() -> bool {
    static VIA_PARSED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *VIA_PARSED.get_or_init(|| std::env::var_os("PINTAILDB_SLT_PARSED").is_some_and(|v| v == "1"))
}

impl PintailConnection {
    /// Runs `sql` one parsed statement at a time; the result is the last one's. Text that doesn't parse runs as text,
    /// so that its error is the one `query` gives.
    fn query_parsed(&mut self, sql: &str) -> pintaildb::Result<pintaildb::QueryResult> {
        let Ok(statements) = self.0.parse(sql) else {
            return self.0.query(sql);
        };
        if statements.is_empty() {
            return self.0.query(sql);
        }
        let mut last = None;
        for statement in statements {
            last = Some(self.0.query_statement(statement)?);
        }
        Ok(last.expect("one statement at least"))
    }
}

impl Connection for PintailConnection {
    fn query(&mut self, sql: &str) -> Result<QueryOutput, String> {
        self.query_timed(sql).map(|(output, _)| output)
    }

    fn query_timed(&mut self, sql: &str) -> Result<(QueryOutput, std::time::Duration), String> {
        let started = std::time::Instant::now();
        let result = if via_parsed() {
            self.query_parsed(sql)
        } else {
            self.0.query(sql)
        }
        .map_err(|e| e.to_string())?;
        let elapsed = started.elapsed();
        let types = result.types.iter().map(column_type).collect();
        // the values turn into text in the session, as C++ casts them to VARCHAR with the connection's context
        let rows = self.0.in_session(|| {
            let mut rows = Vec::with_capacity(result.row_count());
            for row in 0..result.row_count() {
                let mut cells = Vec::with_capacity(result.column_count());
                for column in 0..result.column_count() {
                    let value = result.value(column, row);
                    cells.push(if value.is_null() {
                        None
                    } else {
                        Some(value.try_to_string().map_err(|e| e.to_string())?)
                    });
                }
                rows.push(cells);
            }
            Ok::<_, String>(rows)
        })?;
        Ok((
            QueryOutput {
                names: result.names,
                types,
                rows,
            },
            elapsed,
        ))
    }

    fn load_extension(&mut self, name: &str) -> bool {
        // PINTAILDB_EXTENSION_DIR: an extension with a file `name.pintaildb_extension` there is loaded from it (for a
        // runner built without that extension linked in: `--no-default-features` leaves out excel)
        if let Some(dir) = std::env::var_os("PINTAILDB_EXTENSION_DIR") {
            let path = std::path::Path::new(&dir).join(format!("{name}.pintaildb_extension"));
            if path.is_file() {
                let load = format!("LOAD '{}'", path.display().to_string().replace('\'', "''"));
                return self.query("SET allow_unsigned_extensions = true").is_ok() && self.query(&load).is_ok();
            }
        }
        // what pintail has compiled in; ICU changes the database once loaded, as `LOAD icu` does
        match name {
            "parquet" | "json" | "tpch" | "tpcds" | "autocomplete" | "excel" | "azure" | "encodings" | "inet"
            | "avro" | "fts" => true,
            "icu" => self.query("LOAD icu").is_ok(),
            // httpfs and aws are compiled in; loading them adds their settings (and aws its default secrets)
            "httpfs" => self.query("LOAD httpfs").is_ok(),
            "aws" => self.query("LOAD aws").is_ok(),
            // iceberg is compiled in; loading it adds its settings
            "iceberg" => self.query("LOAD iceberg").is_ok(),
            _ => false,
        }
    }
}

/// The comparison category of a result column (as the reference engine maps C API types).
fn column_type(ty: &pintaildb::LogicalType) -> ColumnType {
    use pintaildb::LogicalTypeId::*;
    match ty.id() {
        Boolean => ColumnType::Boolean,
        TinyInt | SmallInt | Integer | BigInt | HugeInt | UTinyInt | USmallInt | UInteger | UBigInt | UHugeInt => {
            ColumnType::Integer
        }
        Float => ColumnType::Float,
        Double => ColumnType::Double,
        Decimal => ColumnType::Decimal {
            scale: ty.decimal_properties().map_or(0, |(_, scale)| scale),
        },
        _ => ColumnType::Other,
    }
}

#[cfg(feature = "reference-api")]
pub use reference::ReferenceEngine;

#[cfg(feature = "reference-api")]
mod reference {
    //! The C++ baseline engine, linked through its C API.

    use super::{ColumnType, Connection, Database, Engine, QueryOutput};
    use crate::reference_ffi as ffi;
    use std::ffi::{CStr, CString};
    use std::path::Path;
    use std::ptr;

    pub struct ReferenceEngine;

    impl ReferenceEngine {
        pub fn version() -> String {
            // SAFETY: pintaildb_library_version returns a static NUL-terminated string.
            unsafe { CStr::from_ptr(ffi::pintaildb_library_version()) }
                .to_string_lossy()
                .into_owned()
        }
    }

    impl Engine for ReferenceEngine {
        fn name(&self) -> &str {
            "reference"
        }

        fn names(&self) -> crate::parser::Names {
            crate::parser::Names::Baseline
        }

        fn open(&self, path: Option<&Path>, read_only: bool) -> Result<Box<dyn Database>, String> {
            let path_c = match path {
                Some(p) => Some(CString::new(p.to_string_lossy().as_bytes()).map_err(|e| e.to_string())?),
                None => None,
            };
            let mut config: ffi::pintaildb_config = ptr::null_mut();
            let mut db: ffi::pintaildb_database = ptr::null_mut();
            let mut error: *mut std::os::raw::c_char = ptr::null_mut();
            // SAFETY: every out-pointer is valid; config is destroyed before returning and the
            // error string is freed with pintaildb_free as the C API requires.
            unsafe {
                if ffi::pintaildb_create_config(&mut config) != ffi::PintailDBSuccess {
                    return Err("failed to create config".into());
                }
                let set = |name: &str, value: &str| {
                    let (n, v) = (CString::new(name).unwrap(), CString::new(value).unwrap());
                    ffi::pintaildb_set_config(config, n.as_ptr(), v.as_ptr());
                };
                set("access_mode", if read_only { "READ_ONLY" } else { "AUTOMATIC" });
                // Match the C++ unittest defaults: extensions are linked statically, never downloaded.
                set("autoinstall_known_extensions", "false");
                set("autoload_known_extensions", "true");
                let path_ptr = path_c.as_ref().map_or(ptr::null(), |p| p.as_ptr());
                let state = ffi::pintaildb_open_ext(path_ptr, &mut db, config, &mut error);
                ffi::pintaildb_destroy_config(&mut config);
                if state != ffi::PintailDBSuccess {
                    let message = if error.is_null() {
                        "failed to open database".to_string()
                    } else {
                        let m = CStr::from_ptr(error).to_string_lossy().into_owned();
                        ffi::pintaildb_free(error.cast());
                        m
                    };
                    return Err(message);
                }
            }
            Ok(Box::new(ReferenceDatabase(db)))
        }
    }

    struct ReferenceDatabase(ffi::pintaildb_database);

    // SAFETY: a C++ baseline database handle may be used from any thread; connections are created
    // per thread and the database itself is internally synchronized.
    unsafe impl Send for ReferenceDatabase {}
    // SAFETY: see above.
    unsafe impl Sync for ReferenceDatabase {}

    impl Drop for ReferenceDatabase {
        fn drop(&mut self) {
            // SAFETY: the handle came from pintaildb_open_ext and all connections borrow nothing
            // from it at the Rust level, but the C++ baseline keeps the instance alive until they close.
            unsafe { ffi::pintaildb_close(&mut self.0) };
        }
    }

    impl Database for ReferenceDatabase {
        fn connect(&self) -> Result<Box<dyn Connection>, String> {
            let mut con: ffi::pintaildb_connection = ptr::null_mut();
            // SAFETY: self.0 is an open database and con is a valid out-pointer.
            if unsafe { ffi::pintaildb_connect(self.0, &mut con) } != ffi::PintailDBSuccess {
                return Err("failed to connect".into());
            }
            Ok(Box::new(ReferenceConnection(con)))
        }
    }

    struct ReferenceConnection(ffi::pintaildb_connection);

    // SAFETY: a connection is only used by one thread at a time (it is owned, not shared).
    unsafe impl Send for ReferenceConnection {}

    impl Drop for ReferenceConnection {
        fn drop(&mut self) {
            // SAFETY: the handle came from pintaildb_connect.
            unsafe { ffi::pintaildb_disconnect(&mut self.0) };
        }
    }

    fn column_type(result: &mut ffi::pintaildb_result, col: u64) -> ColumnType {
        // SAFETY: result is a successful materialized result and col is in range.
        unsafe {
            match ffi::pintaildb_column_type(result, col) {
                ffi::PINTAILDB_TYPE_PINTAILDB_TYPE_BOOLEAN => ColumnType::Boolean,
                ffi::PINTAILDB_TYPE_PINTAILDB_TYPE_TINYINT
                | ffi::PINTAILDB_TYPE_PINTAILDB_TYPE_SMALLINT
                | ffi::PINTAILDB_TYPE_PINTAILDB_TYPE_INTEGER
                | ffi::PINTAILDB_TYPE_PINTAILDB_TYPE_BIGINT
                | ffi::PINTAILDB_TYPE_PINTAILDB_TYPE_HUGEINT
                | ffi::PINTAILDB_TYPE_PINTAILDB_TYPE_UTINYINT
                | ffi::PINTAILDB_TYPE_PINTAILDB_TYPE_USMALLINT
                | ffi::PINTAILDB_TYPE_PINTAILDB_TYPE_UINTEGER
                | ffi::PINTAILDB_TYPE_PINTAILDB_TYPE_UBIGINT
                | ffi::PINTAILDB_TYPE_PINTAILDB_TYPE_UHUGEINT => ColumnType::Integer,
                ffi::PINTAILDB_TYPE_PINTAILDB_TYPE_FLOAT => ColumnType::Float,
                ffi::PINTAILDB_TYPE_PINTAILDB_TYPE_DOUBLE => ColumnType::Double,
                ffi::PINTAILDB_TYPE_PINTAILDB_TYPE_DECIMAL => {
                    let mut logical = ffi::pintaildb_column_logical_type(result, col);
                    let scale = ffi::pintaildb_decimal_scale(logical);
                    ffi::pintaildb_destroy_logical_type(&mut logical);
                    ColumnType::Decimal { scale }
                }
                _ => ColumnType::Other,
            }
        }
    }

    /// A raw result: the output, whether some non-NULL value had no C API string form (nested
    /// types such as STRUCT and LIST), and whether the statement was a SELECT.
    struct RawResult {
        output: QueryOutput,
        unrenderable: bool,
        is_select: bool,
        /// how long `pintaildb_query` took
        elapsed: std::time::Duration,
    }

    impl ReferenceConnection {
        fn run(&mut self, sql: &str) -> Result<RawResult, String> {
            let sql = CString::new(sql).map_err(|e| e.to_string())?;
            // SAFETY: pintaildb_result is a plain C struct that pintaildb_query fully initializes.
            let mut result: ffi::pintaildb_result = unsafe { std::mem::zeroed() };
            // SAFETY: the connection is open, sql is NUL-terminated, and result is destroyed on
            // every path below. Strings from pintaildb_value_string are freed with pintaildb_free.
            unsafe {
                let started = std::time::Instant::now();
                let state = ffi::pintaildb_query(self.0, sql.as_ptr(), &mut result);
                let elapsed = started.elapsed();
                if state != ffi::PintailDBSuccess {
                    let error = ffi::pintaildb_result_error(&mut result);
                    let message = if error.is_null() {
                        "unknown error".to_string()
                    } else {
                        CStr::from_ptr(error).to_string_lossy().into_owned()
                    };
                    ffi::pintaildb_destroy_result(&mut result);
                    return Err(message);
                }
                let is_select = ffi::pintaildb_result_statement_type(result)
                    == ffi::pintaildb_statement_type_PINTAILDB_STATEMENT_TYPE_SELECT;
                let columns = ffi::pintaildb_column_count(&mut result);
                let rows = ffi::pintaildb_row_count(&mut result);
                let mut output = QueryOutput::default();
                let mut unrenderable = false;
                for col in 0..columns {
                    let name = ffi::pintaildb_column_name(&mut result, col);
                    output.names.push(CStr::from_ptr(name).to_string_lossy().into_owned());
                    output.types.push(column_type(&mut result, col));
                }
                for row in 0..rows {
                    let mut cells = Vec::with_capacity(columns as usize);
                    for col in 0..columns {
                        if ffi::pintaildb_value_is_null(&mut result, col, row) {
                            cells.push(None);
                            continue;
                        }
                        // pintaildb_value_string keeps embedded NUL bytes, unlike pintaildb_value_varchar.
                        let s = ffi::pintaildb_value_string(&mut result, col, row);
                        if s.data.is_null() {
                            unrenderable = true;
                            cells.push(None);
                            continue;
                        }
                        let bytes = std::slice::from_raw_parts(s.data.cast::<u8>(), s.size as usize);
                        cells.push(Some(String::from_utf8_lossy(bytes).into_owned()));
                        ffi::pintaildb_free(s.data.cast());
                    }
                    output.rows.push(cells);
                }
                ffi::pintaildb_destroy_result(&mut result);
                Ok(RawResult {
                    output,
                    unrenderable,
                    is_select,
                    elapsed,
                })
            }
        }
    }

    impl Connection for ReferenceConnection {
        fn query(&mut self, sql: &str) -> Result<QueryOutput, String> {
            self.query_timed(sql).map(|(output, _)| output)
        }

        fn query_timed(&mut self, sql: &str) -> Result<(QueryOutput, std::time::Duration), String> {
            let raw = self.run(sql)?;
            let elapsed = raw.elapsed;
            let mut output = raw.output;
            if raw.unrenderable && raw.is_select {
                // The C++ runner renders values with a VARCHAR cast, so re-run the SELECT with
                // every column cast to VARCHAR and take the strings from that run.
                let inner = sql.trim().trim_end_matches(';');
                let wrapped = format!("SELECT COLUMNS(*)::VARCHAR FROM ({inner}\n)");
                if let Ok(cast) = self.run(&wrapped)
                    && cast.output.row_count() == output.row_count()
                    && cast.output.column_count() == output.column_count()
                {
                    output.rows = cast.output.rows;
                }
            }
            Ok((output, elapsed))
        }
    }
}
