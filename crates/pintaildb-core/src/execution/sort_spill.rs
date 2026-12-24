//! The rows of a window without partitions that are more than the memory limit has room for: a sort takes them
//! ([`super::external_sort`]), in the order of the window, and gives them back in parts that threads read at once.

use super::expression_executor::execute;
use super::external_sort::{LocalRows, MORSEL_ROWS, Merge, SortRows};
use super::temporary::current;
use crate::planner::expression::{BoundExpr, BoundExprKind};
use pintaildb_common::Result;
use pintaildb_common::sort_key::{OrderModifiers, SortedRows};
use pintaildb_common::types::LogicalType;
use pintaildb_common::vector::DataChunk;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

/// Takes rows in any order, from any thread.
#[derive(Debug)]
pub struct SortSpill {
    rows: SortRows,
    /// what goes after the columns of a row: the values of the order that aren't among them
    keys: Vec<BoundExpr>,
    /// the column of each value of the order
    order: Vec<(usize, OrderModifiers)>,
    count: AtomicU64,
}

impl SortSpill {
    pub fn new(types: &[LogicalType], orders: Vec<(BoundExpr, OrderModifiers)>) -> Self {
        let mut types = types.to_vec();
        let mut keys = Vec::new();
        let mut order = Vec::with_capacity(orders.len());
        for (key, modifiers) in orders {
            let column = match &key.kind {
                BoundExprKind::Reference(column) => *column,
                _ => {
                    types.push(key.return_type.clone());
                    keys.push(key);
                    types.len() - 1
                }
            };
            order.push((column, modifiers));
        }
        Self {
            rows: SortRows::new(types, order.clone()),
            keys,
            order,
            count: AtomicU64::new(0),
        }
    }

    /// The next rows of morsel `morsel` of a stage. A thread keeps `local` for them until it is done ([`Self::end`]).
    pub fn sink(
        &self,
        local: &mut Option<(usize, LocalRows)>,
        stage: usize,
        morsel: usize,
        chunk: &DataChunk,
    ) -> Result<()> {
        if local.as_ref().is_some_and(|(of, _)| *of != stage) {
            self.end(local.take());
        }
        let (_, local) = local.get_or_insert_with(|| (stage, self.rows.rows_of(stage)));
        self.count.fetch_add(chunk.len() as u64, Ordering::Relaxed);
        if self.keys.is_empty() {
            return self.rows.sink_on_thread(local, morsel, chunk);
        }
        let mut columns = chunk.columns().to_vec();
        for key in &self.keys {
            columns.push(execute(key, chunk)?);
        }
        let chunk = DataChunk::from_columns(columns, chunk.len());
        self.rows.sink_on_thread(local, morsel, &chunk)
    }

    pub fn end(&self, local: Option<(usize, LocalRows)>) {
        if let Some((_, local)) = local {
            self.rows.add(local);
        }
    }

    pub fn finish(self) -> Result<SortedInput> {
        self.rows.finish()?;
        let rows = match self.rows.merged() {
            Some(merge) => Rows::Merged(merge),
            None => Rows::InMemory(self.rows.sorted().expect("the rows are sorted")),
        };
        Ok(SortedInput {
            rows,
            order: self.order,
            count: self.count.into_inner(),
            _sort: self.rows,
        })
    }
}

/// The rows in their order, and rows with equal values in the order they came.
#[derive(Debug)]
pub struct SortedInput {
    rows: Rows,
    order: Vec<(usize, OrderModifiers)>,
    count: u64,
    /// holds what the rows take of the memory limit
    _sort: SortRows,
}

#[derive(Debug)]
enum Rows {
    Merged(Arc<Merge>),
    /// what the operator had no room for, the sort had
    InMemory(Arc<SortedRows>),
}

impl SortedInput {
    /// How many rows there are.
    pub fn len(&self) -> u64 {
        self.count
    }

    /// The columns of the order: those that a row did not have come after its own.
    pub fn order(&self) -> &[(usize, OrderModifiers)] {
        &self.order
    }

    /// The rows come in so many parts.
    pub fn parts(&self) -> usize {
        match &self.rows {
            Rows::Merged(merge) => merge.parts(),
            Rows::InMemory(rows) => rows.len().div_ceil(MORSEL_ROWS),
        }
    }

    /// How many parts there is room for at once.
    pub fn at_once(&self) -> usize {
        match &self.rows {
            Rows::Merged(merge) => merge.at_once(),
            Rows::InMemory(_) => current().threads().max(1),
        }
    }

    pub fn part(&self, index: usize) -> Result<Vec<DataChunk>> {
        match &self.rows {
            Rows::Merged(merge) => merge.part(index),
            Rows::InMemory(rows) => {
                let start = index * MORSEL_ROWS;
                Ok(rows.gather(start..rows.len().min(start + MORSEL_ROWS)))
            }
        }
    }
}
