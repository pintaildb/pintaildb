//! The functions that only the shell has (`ShellExtension`): `getenv` and `shell_history`.

use pintaildb::udf::{
    ScalarUdf, ScalarUdfBindInput, ScalarUdfExecutor, ScalarUdfOverload, ScalarUdfSet, TableUdf, TableUdfBindInput,
    TableUdfBinding, TableUdfOverload, TableUdfRun, TableUdfScan, TableUdfSet, Vector,
};
use pintaildb::{Connection, DataChunk, Error, ErrorKind, LogicalType, Result, Value};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

/// What the functions read from the shell.
#[derive(Clone, Default)]
pub struct Shared {
    /// whether `enable_external_access` was off after the last statement
    closed: Arc<AtomicBool>,
    /// what was typed at the prompt, oldest first
    history: Arc<Mutex<Vec<String>>>,
}

impl Shared {
    /// Makes the functions callable on the database of `conn`.
    pub fn register(&self, conn: &mut Connection) -> Result<()> {
        self.note_settings(conn);
        conn.register_scalar_functions(ScalarUdfSet {
            name: "getenv".to_string(),
            functions: vec![ScalarUdfOverload {
                name: "getenv".to_string(),
                arguments: vec![LogicalType::VARCHAR],
                varargs: None,
                return_type: LogicalType::VARCHAR,
                special_handling: false,
                volatile: false,
                function: Arc::new(GetEnv(self.closed.clone())),
            }],
        })?;
        conn.register_table_functions(TableUdfSet {
            name: "shell_history".to_string(),
            functions: vec![Arc::new(TableUdfOverload {
                name: "shell_history".to_string(),
                arguments: Vec::new(),
                named_parameters: Vec::new(),
                projection_pushdown: false,
                function: Arc::new(ShellHistory(self.history.clone())),
            })],
        })
    }

    /// Takes over the setting that `getenv` depends on; before and after each statement, as any may change it, and a
    /// command of the shell too.
    pub fn note_settings(&self, conn: &Connection) {
        let closed = conn.setting("enable_external_access") == Some(Value::boolean(false));
        self.closed.store(closed, Ordering::Relaxed);
    }

    pub fn set_history(&self, entries: Vec<String>) {
        if let Ok(mut history) = self.history.lock() {
            *history = entries;
        }
    }
}

/// `getenv(name)`: an environment variable, or an empty text where it is not set.
struct GetEnv(Arc<AtomicBool>);

impl GetEnv {
    fn check(&self) -> Result<()> {
        if self.0.load(Ordering::Relaxed) {
            return Err(Error::new(
                ErrorKind::Permission,
                "getenv is disabled through configuration",
            ));
        }
        Ok(())
    }
}

impl ScalarUdf for GetEnv {
    fn bind(&self, _: &ScalarUdfBindInput<'_>) -> Result<Arc<dyn ScalarUdfExecutor>> {
        self.check()?;
        Ok(Arc::new(GetEnv(self.0.clone())))
    }
}

impl ScalarUdfExecutor for GetEnv {
    fn execute(&self, arguments: &DataChunk, result: &mut Vector) -> Result<()> {
        // (a prepared statement may have been bound before the setting changed)
        self.check()?;
        let names = arguments.column(0);
        result.write_strs(arguments.len(), |row, text| {
            let Some(name) = names.str_at(row) else {
                return false;
            };
            if let Some(value) = std::env::var_os(&*String::from_utf8_lossy(name)) {
                text.extend_from_slice(value.to_string_lossy().as_bytes());
            }
            true
        });
        Ok(())
    }
}

/// `shell_history()`: what was typed at the prompt, numbered as `.history` does.
struct ShellHistory(Arc<Mutex<Vec<String>>>);

impl TableUdf for ShellHistory {
    fn bind(&self, _: TableUdfBindInput) -> Result<TableUdfBinding> {
        let count = self.0.lock().map_or(0, |history| history.len());
        Ok(TableUdfBinding {
            names: vec!["id".to_string(), "sql".to_string()],
            types: vec![LogicalType::BIGINT, LogicalType::VARCHAR],
            cardinality: Some((count as u64, false)),
            scan: Arc::new(ShellHistory(self.0.clone())),
        })
    }
}

impl TableUdfScan for ShellHistory {
    fn init(&self, _: &[usize]) -> Result<Box<dyn TableUdfRun>> {
        let entries = self.0.lock().map(|history| history.clone()).unwrap_or_default();
        Ok(Box::new(HistoryRun { entries, next: 0 }))
    }
}

struct HistoryRun {
    entries: Vec<String>,
    next: usize,
}

impl TableUdfRun for HistoryRun {
    fn next(&mut self, output: &mut DataChunk) -> Result<()> {
        let end = self.entries.len().min(self.next + output.capacity());
        let rows = &self.entries[self.next..end];
        for (slot, id) in output.column_mut(0).data_mut::<i64>().iter_mut().zip(self.next..end) {
            *slot = id as i64 + 1;
        }
        output.column_mut(1).set_strs(rows.iter().map(|entry| entry.as_bytes()));
        output.set_len(rows.len());
        self.next = end;
        Ok(())
    }
}
