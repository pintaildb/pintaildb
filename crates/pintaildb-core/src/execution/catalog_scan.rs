// Ported from cpp-baseline/src/function/table/system/system_catalog_scanner.cpp @ rust-port-baseline
//
//! The scan of `pintaildb_tables()`, `pintaildb_views()` and `pintaildb_columns()` with the filters on their identity
//! columns (`SystemCatalogScanner`). Their rows are computed while binding, so what the filters prune here is rows;
//! the counters EXPLAIN ANALYZE shows are those C++ counts as it walks the catalogs, schemas and entries.

use super::expression_executor::evaluate_scalar;
use crate::planner::expression::{BoundExpr, BoundExprKind, ColumnBinding};
use crate::planner::logical::{CatalogScan, CatalogScanSchema};
use pintaildb_common::value::Value;

/// `SystemCatalogScannerStats`: of each level, how many it kept of how many it looked at.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CatalogScanStats {
    pub catalogs: (u64, u64),
    pub schemas: (u64, u64),
    pub entries: (u64, u64),
}

impl CatalogScanStats {
    /// `SystemCatalogScanner::ReportMetrics`.
    pub fn extra_info(&self) -> Vec<(String, String)> {
        let pair = |(scanned, total): (u64, u64)| format!("{scanned}/{total}");
        vec![
            ("Catalogs Scanned".to_string(), pair(self.catalogs)),
            ("Schemas Scanned".to_string(), pair(self.schemas)),
            ("Entries Scanned".to_string(), pair(self.entries)),
        ]
    }
}

/// The column a filter is on: all its column references are to one column.
fn filter_column(filter: &BoundExpr) -> Option<ColumnBinding> {
    fn visit(expr: &BoundExpr, found: &mut Option<ColumnBinding>) {
        if let BoundExprKind::ColumnRef { binding, .. } = &expr.kind {
            *found = Some(*binding);
        }
        for child in expr.children() {
            visit(child, found);
        }
    }
    let mut found = None;
    visit(filter, &mut found);
    found
}

/// `SchemaScanFilters::Satisfies`: the filters on `column` all hold for `value`. A filter that can't be evaluated
/// rejects it, as a NULL does.
fn satisfies(filters: &[(ColumnBinding, &BoundExpr)], column: usize, value: &Value) -> bool {
    filters
        .iter()
        .filter(|(binding, _)| binding.column_index == column)
        .all(|(binding, filter)| {
            let mut filter = (*filter).clone();
            filter.walk_mut(&mut |e| {
                if let BoundExprKind::ColumnRef { binding: column, .. } = &e.kind
                    && column == binding
                {
                    e.kind = BoundExprKind::Constant(value.clone());
                }
            });
            evaluate_scalar(&filter).is_ok_and(|result| result == Value::boolean(true))
        })
}

/// The rows of the scan its filters keep, and what it counted (`GetEntries` over `GetSchemasWithFilters`).
pub fn apply(scan: &CatalogScan, rows: &[Vec<BoundExpr>]) -> (Vec<Vec<BoundExpr>>, CatalogScanStats) {
    let filters: Vec<(ColumnBinding, &BoundExpr)> = scan
        .filters
        .iter()
        .filter_map(|filter| Some((filter_column(filter)?, filter)))
        .collect();
    let columns = &scan.columns;
    let on = |column: Option<usize>| column.is_some_and(|c| filters.iter().any(|(b, _)| b.column_index == c));
    let accepts = |column: Option<usize>, value: Value| column.is_none_or(|c| satisfies(&filters, c, &value));
    let schema_level =
        on(columns.database_name) || on(columns.database_oid) || on(columns.schema_name) || on(columns.schema_oid);

    let mut stats = CatalogScanStats::default();
    // without filters on catalogs or schemas, `Catalog::GetAllSchemas` lists them all, uncounted
    let mut schemas: Vec<&CatalogScanSchema> = Vec::new();
    if schema_level {
        let mut databases: Vec<(&str, i64)> = Vec::new();
        for schema in scan.schemas.iter() {
            if !databases.contains(&(schema.database.as_str(), schema.database_oid)) {
                databases.push((schema.database.as_str(), schema.database_oid));
            }
        }
        for (database, database_oid) in databases {
            stats.catalogs.1 += 1;
            if !accepts(columns.database_name, Value::varchar(database))
                || !accepts(columns.database_oid, Value::bigint(database_oid))
            {
                continue;
            }
            stats.catalogs.0 += 1;
            for schema in scan.schemas.iter().filter(|s| s.database == database) {
                stats.schemas.1 += 1;
                if !accepts(columns.schema_name, Value::varchar(&schema.schema))
                    || !accepts(columns.schema_oid, Value::bigint(schema.schema_oid))
                {
                    continue;
                }
                stats.schemas.0 += 1;
                schemas.push(schema);
            }
        }
    } else {
        schemas.extend(scan.schemas.iter());
    }

    // `GetSchemaEntries`: the default scan of a schema applies the entry filters itself, so it returns only those
    let mut entries: Vec<(i64, i64)> = Vec::new();
    for schema in &schemas {
        for (name, oid) in &schema.entries {
            if accepts(columns.entry_name, Value::varchar(name)) && accepts(columns.entry_oid, Value::bigint(*oid)) {
                entries.push((schema.schema_oid, *oid));
            }
        }
    }
    stats.entries = (entries.len() as u64, entries.len() as u64);

    // the rows of the entries kept
    let value = |row: &[BoundExpr], column: Option<usize>| match column.and_then(|c| row.get(c)).map(|e| &e.kind) {
        Some(BoundExprKind::Constant(value)) => Some(value.clone()),
        _ => None,
    };
    let kept = rows
        .iter()
        .filter(|row| {
            let schema_oid = value(row, columns.schema_oid)
                .and_then(|v| v.as_i128())
                .map(|v| v as i64);
            let entry_oid = value(row, columns.entry_oid)
                .and_then(|v| v.as_i128())
                .map(|v| v as i64);
            match (schema_oid, entry_oid) {
                (Some(schema_oid), Some(entry_oid)) => entries.contains(&(schema_oid, entry_oid)),
                // without the columns to place a row, the filters decide it alone
                _ => filters.iter().all(|(binding, _)| {
                    value(row, Some(binding.column_index))
                        .is_some_and(|value| satisfies(&filters, binding.column_index, &value))
                }),
            }
        })
        .cloned()
        .collect();
    (kept, stats)
}
