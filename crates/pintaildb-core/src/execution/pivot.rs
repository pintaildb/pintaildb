// Ported from cpp-baseline/src/execution/operator/projection/physical_pivot.cpp @ rust-port-baseline
//
//! `PhysicalPivot`: the last stage of a PIVOT past `pivot_filter_threshold` values. Its input has a row per group:
//! the groups, a list of the values of each aggregate, and the list of the pivot keys those values belong to. Each
//! value moves to the column of its key and aggregate; a column whose key the group lacks gets the aggregate of no
//! rows.

use super::physical::PhysicalOperator;
use crate::planner::expression::BoundAggregate;
use pintaildb_common::types::{ListEntry, LogicalType};
use pintaildb_common::value::Value;
use pintaildb_common::vector::{DataChunk, SelectionVector, StringCopy, Vector};
use pintaildb_common::{Error, ErrorKind, Result};
use std::collections::HashMap;

#[derive(Debug)]
pub struct PhysicalPivot {
    pub types: Vec<LogicalType>,
    pub group_count: usize,
    /// the key of each pivot key that has a column: the first of its columns, aggregates follow
    pivot_map: HashMap<String, usize>,
    /// `empty_aggregates`: the result of each aggregate over no rows, or why it has none
    empty_aggregates: Result<Vec<Value>>,
    pub children: Vec<Box<dyn PhysicalOperator>>,
}

impl PhysicalPivot {
    pub fn new(
        types: Vec<LogicalType>,
        group_count: usize,
        pivot_values: &[String],
        aggregates: &[BoundAggregate],
        children: Vec<Box<dyn PhysicalOperator>>,
    ) -> Self {
        let mut pivot_map = HashMap::new();
        for (p, value) in pivot_values.iter().enumerate() {
            pivot_map.entry(value.clone()).or_insert(group_count + p);
        }
        // initialize an empty state for each aggregate and finalize it immediately
        let empty_aggregates = aggregates
            .iter()
            .map(|aggregate| {
                let state = aggregate.function.kind.initial_state();
                let mut column = Vector::new(aggregate.return_type.clone(), 1);
                let input = aggregate.children.first().map(|c| &c.return_type);
                aggregate
                    .function
                    .finalize_into(&[state], &aggregate.return_type, input, &mut column)?;
                Ok(column.get_value(0))
            })
            .collect();
        Self {
            types,
            group_count,
            pivot_map,
            empty_aggregates,
            children,
        }
    }
}

/// `vector`, flat, of `count` rows.
fn flat(vector: &Vector, count: usize) -> Vector {
    let mut flat = vector.clone();
    flat.flatten(count);
    flat
}

impl PhysicalOperator for PhysicalPivot {
    fn name(&self) -> &'static str {
        "PIVOT"
    }
    fn types(&self) -> &[LogicalType] {
        &self.types
    }
    fn children(&self) -> &[Box<dyn PhysicalOperator>] {
        &self.children
    }
    fn parallel_operator(&self) -> bool {
        true
    }
    fn execute(&self, input: DataChunk) -> Result<DataChunk> {
        let empty_aggregates = self.empty_aggregates.as_ref().map_err(Clone::clone)?;
        let rows = input.len();
        let aggregate_count = empty_aggregates.len();
        let keys = flat(input.column(self.group_count + aggregate_count), rows);
        let key_entries = keys.data::<ListEntry>();
        let key_child = flat(keys.list_child(), keys.list_size());
        let values: Vec<Vector> = (0..aggregate_count)
            .map(|a| flat(input.column(self.group_count + a), rows))
            .collect();

        // the row of the list values each pivot column takes, by default the aggregate of no rows, which goes after
        // the values of its aggregate
        let pivot_columns = self.types.len() - self.group_count;
        let mut sources: Vec<Vec<u32>> = (0..pivot_columns)
            .map(|c| {
                let a = c % aggregate_count;
                vec![values[a].list_size() as u32; rows]
            })
            .collect();
        for (r, entry) in key_entries.iter().enumerate().take(rows) {
            if !keys.is_valid(r) {
                continue;
            }
            for l in 0..entry.length as usize {
                let at = entry.offset as usize + l;
                let Some(key) = key_child.str_at(at) else {
                    continue;
                };
                // a key that is not in the pivot list is left out
                let Some(&column) = std::str::from_utf8(key).ok().and_then(|k| self.pivot_map.get(k)) else {
                    continue;
                };
                for (a, list) in values.iter().enumerate() {
                    let value_entry = list.data::<ListEntry>()[r];
                    if value_entry.length != entry.length {
                        return Err(Error::new(
                            ErrorKind::Internal,
                            "Pivot - unaligned lists between values and columns!?",
                        ));
                    }
                    sources[column - self.group_count + a][r] = (value_entry.offset as usize + l) as u32;
                }
            }
        }

        // the values of each aggregate followed by its aggregate of no rows
        let mut extended = Vec::with_capacity(aggregate_count);
        for (list, empty) in values.iter().zip(empty_aggregates) {
            let child = list.list_child();
            let size = list.list_size();
            let mut column = Vector::new(child.logical_type().clone(), size + 1);
            column.copy_range_from(child, 0, size, 0, StringCopy::Reference);
            let mut empty_vector = Vector::new(child.logical_type().clone(), 1);
            empty_vector.set_value(0, empty)?;
            column.copy_range_from(&empty_vector, 0, 1, size, StringCopy::Reference);
            extended.push(column);
        }

        let mut columns: Vec<Vector> = (0..self.group_count).map(|i| input.column(i).clone()).collect();
        for (c, rows_of) in sources.into_iter().enumerate() {
            let source = &extended[c % aggregate_count];
            let mut column = Vector::new(self.types[self.group_count + c].clone(), rows);
            column.copy_from(
                source,
                &SelectionVector::from_vec(rows_of),
                rows,
                0,
                StringCopy::Reference,
            );
            columns.push(column);
        }
        Ok(DataChunk::from_columns(columns, rows))
    }
}
