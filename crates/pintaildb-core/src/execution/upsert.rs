// Ported from the conflict handling of cpp-baseline/src/execution/operator/persistent/physical_insert.cpp
// and the semantics of the MERGE INTO that
// cpp-baseline/src/planner/binder/statement/bind_insert.cpp generates @ rust-port-baseline
//
//! INSERT ... ON CONFLICT. The rows of the input count in their order: each updates the row it conflicts with, which
//! can be one that the same statement added or updated before, or goes in as a new row. (DuckDB keeps one row of
//! each key and drops the others, with the changes they would make.)

use super::art::key::ArtKey;
use super::constraints::{self, current_keys, index_of, keys_of};
use super::expression_executor::execute;
use super::physical::check_buffered;
use crate::catalog::{TableCatalogEntry, TableKey};
use crate::planner::expression::BoundExprKind;
use crate::planner::logical::OnConflict;
use pintaildb_common::column_data::ColumnDataCollection;
use pintaildb_common::value::Value;
use pintaildb_common::vector::{DataChunk, SelectionVector, StringCopy};
use pintaildb_common::{Error, ErrorKind, Result, STANDARD_VECTOR_SIZE};
use std::collections::HashMap;
use std::sync::Arc;

/// Where a row of the input is: its chunk and its row in there.
type InputRow = (usize, usize);

/// A row that DO UPDATE changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Target {
    /// a row of the table, by its position
    Stored(usize),
    /// a row that this statement adds, by its place among them
    New(usize),
}

/// What each row of the input does.
struct SplitInput {
    /// the rows that conflict, in the order of the input, each with the row it updates; none with DO NOTHING
    conflicts: Vec<(Target, InputRow)>,
    inserts: Vec<InputRow>,
    /// whether a row can be updated more than once, or updated after it was added
    repeated: bool,
}

/// The new contents of the rows that DO UPDATE changed.
struct Updated {
    /// each version of them
    rows: ColumnDataCollection,
    /// the newest one of each row
    latest: Vec<(Target, Version)>,
    /// where each row is in `latest`, if one can be there twice
    places: Option<HashMap<Target, usize>>,
}

/// Where the newest contents of a row are in [`Updated::rows`], and the first row of the input that changed it.
struct Version {
    row: usize,
    input: InputRow,
}

impl Updated {
    fn find(&self, target: Target) -> Option<(&DataChunk, usize)> {
        let place = *self.places.as_ref()?.get(&target)?;
        Some(self.version(self.latest[place].1.row))
    }

    /// The version at `row` of `rows`, as its chunk and its row in there.
    fn version(&self, row: usize) -> (&DataChunk, usize) {
        (self.rows.chunk(row / STANDARD_VECTOR_SIZE), row % STANDARD_VECTOR_SIZE)
    }

    /// `row` of `rows` is now what `target` holds, by the row `input`.
    fn set(&mut self, target: Target, input: InputRow, row: usize) {
        if let Some(places) = &mut self.places {
            let place = *places.entry(target).or_insert(self.latest.len());
            if let Some((_, version)) = self.latest.get_mut(place) {
                version.row = row;
                return;
            }
        }
        self.latest.push((target, Version { row, input }));
    }
}

/// Runs the INSERT of `input`. Returns the rows it changed, and with `returning` those rows.
pub fn upsert(
    table: &Arc<TableCatalogEntry>,
    action: &OnConflict,
    input: &ColumnDataCollection,
    returning: bool,
) -> Result<(u64, ColumnDataCollection)> {
    let mut storage = table.write_storage()?;
    let input_chunks: Vec<&DataChunk> = input.chunks().collect();
    let split = split_input(table, action, &storage, &input_chunks)?;

    let types = table.types();
    let row_of = |chunk: &DataChunk, row: usize| -> Vec<Value> {
        (0..types.len()).map(|c| chunk.column(c).get_value(row)).collect()
    };
    let updated = updated_rows(table, action, &storage, &input_chunks, &split)?;
    // the rows of the table that change, by their positions, each with the place of its new contents in `updated.rows`
    let mut updates: Vec<(usize, usize)> = updated
        .latest
        .iter()
        .filter_map(|(target, version)| match target {
            Target::Stored(position) => Some((*position, version.row)),
            Target::New(_) => None,
        })
        .collect();
    updates.sort_unstable();
    let positions = || updates.iter().map(|(position, _)| *position);

    if let Some(rows) = &action.updated_rows {
        let (before, after) = changed_rows_of(&storage, &updated);
        *rows.before.lock() = Some(before);
        *rows.after.lock() = Some(after);
    }

    let mut new_rows = ColumnDataCollection::new(types.clone());
    let mut results: Vec<(InputRow, Vec<Value>)> = Vec::new();
    for (batch, rows) in split.inserts.chunks(STANDARD_VECTOR_SIZE).enumerate() {
        let mut part = DataChunk::with_capacity(&types, rows.len());
        let contents = rows.iter().enumerate().map(|(index, (chunk, row))| {
            updated
                .find(Target::New(batch * STANDARD_VECTOR_SIZE + index))
                .unwrap_or((input_chunks[*chunk], *row))
        });
        copy_rows(contents, &mut part, 0);
        part.set_len(rows.len());
        new_rows.append(&part);
        if returning {
            results.extend(rows.iter().enumerate().map(|(row, input)| (*input, row_of(&part, row))));
        }
    }
    let inserted = new_rows.len() as u64;
    let changed_rows = updates.len() as u64;
    let moves_rows = table.update_moves_rows(&action.set_columns);
    table.claim_rows(positions(), storage.len(), !moves_rows)?;
    if updates.is_empty() {
        let first_new_row = storage.len();
        for chunk in new_rows.chunks() {
            constraints::verify_not_null(table, chunk)?;
            constraints::verify_append(table, &storage, chunk, first_new_row)?;
            storage.append(chunk);
            check_buffered(&storage)?;
        }
        table.rows_appended(first_new_row);
    } else {
        let mut rewritten = ColumnDataCollection::new(types.clone());
        let mut changed = ColumnDataCollection::new(types.clone());
        for batch in updates.chunks(STANDARD_VECTOR_SIZE) {
            let mut chunk = DataChunk::with_capacity(&types, batch.len());
            copy_rows(batch.iter().map(|(_, row)| updated.version(*row)), &mut chunk, 0);
            chunk.set_len(batch.len());
            verify_updated(table, &chunk)?;
            changed.append(&chunk);
        }
        let mut rest = &updates[..];
        for (index, chunk) in storage.chunks().enumerate() {
            let first_row = index * STANDARD_VECTOR_SIZE;
            let (here, after) =
                rest.split_at(rest.partition_point(|(position, _)| *position < first_row + chunk.len()));
            rest = after;
            if here.is_empty() {
                rewritten.append(chunk);
                continue;
            }
            // the rows as they were, then the new contents of those that change, and of both the ones that stay
            let count = chunk.len();
            let mut both = DataChunk::with_capacity(&types, count + here.len());
            copy_rows((0..count).map(|row| (chunk, row)), &mut both, 0);
            copy_rows_at(here.iter().map(|(_, row)| updated.version(*row)), &mut both, 0, count);
            both.set_len(count + here.len());
            let mut rows: Vec<u32> = (0..count as u32).collect();
            for (index, (position, _)) in here.iter().enumerate() {
                rows[position - first_row] = (count + index) as u32;
            }
            if moves_rows {
                rows.retain(|row| (*row as usize) < count);
            }
            if !rows.is_empty() {
                let count = rows.len();
                both.slice(&SelectionVector::from_vec(rows), count);
                both.flatten();
                rewritten.append(&both);
            }
        }
        if moves_rows {
            for chunk in changed.chunks() {
                rewritten.append(chunk);
            }
        }
        for chunk in new_rows.chunks() {
            constraints::verify_not_null(table, chunk)?;
            constraints::verify_checks(table, chunk)?;
            rewritten.append(chunk);
            changed.append(chunk);
        }
        constraints::verify_key_update(table, &storage, &rewritten, &changed)?;
        let count = storage.len();
        *storage = rewritten;
        if moves_rows {
            let removed: Vec<usize> = positions().collect();
            table.rows_moved(&removed, count);
        } else {
            table.rows_updated_in_place(positions(), &action.set_columns);
            // a commit that writes the log takes its lock first, and then the rows
            drop(storage);
            table.rows_updated(positions(), &action.set_columns, count);
        }
    }

    let mut output = ColumnDataCollection::new(types.clone());
    if returning {
        for (target, version) in &updated.latest {
            if let Target::Stored(_) = target {
                results.push((version.input, updated.rows.row(version.row)));
            }
        }
        results.sort_by_key(|(input_row, _)| *input_row);
        for rows in results.chunks(STANDARD_VECTOR_SIZE) {
            let mut chunk = DataChunk::new(&types);
            for (_, values) in rows {
                chunk.append_row(values)?;
            }
            output.append(&chunk);
        }
    }
    Ok((inserted + changed_rows, output))
}

/// The rows of the table that `updated` changes, in the order of the input: as they are in `storage`, and as they will be.
fn changed_rows_of(storage: &ColumnDataCollection, updated: &Updated) -> (ColumnDataCollection, ColumnDataCollection) {
    let types = storage.types();
    let mut changed: Vec<(usize, &Version)> = updated
        .latest
        .iter()
        .filter_map(|(target, version)| match target {
            Target::Stored(position) => Some((*position, version)),
            Target::New(_) => None,
        })
        .collect();
    changed.sort_by_key(|(_, version)| version.input);
    let stored: Vec<&DataChunk> = storage.chunks().collect();
    let mut before = ColumnDataCollection::new(types.to_vec());
    let mut after = ColumnDataCollection::new(types.to_vec());
    for batch in changed.chunks(STANDARD_VECTOR_SIZE) {
        let append = |rows: &mut ColumnDataCollection, contents: Vec<(&DataChunk, usize)>| {
            let mut chunk = DataChunk::with_capacity(types, batch.len());
            copy_rows(contents.into_iter(), &mut chunk, 0);
            chunk.set_len(batch.len());
            rows.append(&chunk);
        };
        let old = batch
            .iter()
            .map(|(position, _)| (stored[position / STANDARD_VECTOR_SIZE], position % STANDARD_VECTOR_SIZE));
        append(&mut before, old.collect());
        let new = batch.iter().map(|(_, version)| {
            (
                updated.rows.chunk(version.row / STANDARD_VECTOR_SIZE),
                version.row % STANDARD_VECTOR_SIZE,
            )
        });
        append(&mut after, new.collect());
    }
    (before, after)
}

fn verify_updated(table: &TableCatalogEntry, chunk: &DataChunk) -> Result<()> {
    constraints::verify_not_null(table, chunk)?;
    constraints::verify_checks(table, chunk)
}

/// Copies `rows`, each a chunk and a row in it, to the columns of `out` from `first_column` on.
fn copy_rows<'a>(rows: impl Iterator<Item = (&'a DataChunk, usize)>, out: &mut DataChunk, first_column: usize) {
    copy_rows_at(rows, out, first_column, 0);
}

/// As [`copy_rows`], to the rows of `out` from `at` on.
fn copy_rows_at<'a>(
    rows: impl Iterator<Item = (&'a DataChunk, usize)>,
    out: &mut DataChunk,
    first_column: usize,
    mut at: usize,
) {
    let mut copy = |chunk: &DataChunk, rows: Vec<u32>, at: usize| {
        let count = rows.len();
        let rows = SelectionVector::from_vec(rows);
        for (index, column) in chunk.columns().iter().enumerate() {
            out.column_mut(first_column + index)
                .copy_from(column, &rows, count, at, StringCopy::Deep);
        }
    };
    let mut run: Option<(&DataChunk, Vec<u32>)> = None;
    for (chunk, row) in rows {
        match &mut run {
            Some((last, rows)) if std::ptr::eq(*last, chunk) => rows.push(row as u32),
            _ => {
                if let Some((chunk, rows)) = run.replace((chunk, vec![row as u32])) {
                    let count = rows.len();
                    copy(chunk, rows, at);
                    at += count;
                }
            }
        }
    }
    if let Some((chunk, rows)) = run {
        copy(chunk, rows, at);
    }
}

/// Which rows of the input conflict with a row of the table or with an earlier row of the input, and which don't.
fn split_input(
    table: &TableCatalogEntry,
    action: &OnConflict,
    rows: &ColumnDataCollection,
    input: &[&DataChunk],
) -> Result<SplitInput> {
    let keys = current_keys(table, rows)?;
    let keys = keys.as_ref().expect("current_keys built them");
    let indexes: Vec<usize> = action.targets.iter().map(|columns| index_of(table, columns)).collect();
    let table_keys = table.keys();
    let targets: Vec<&TableKey> = indexes.iter().map(|index| &table_keys[*index]).collect();
    // a collated target finds the rows of the table by their collated keys
    let collated: Vec<Option<HashMap<Vec<u8>, usize>>> = action
        .collated_keys
        .iter()
        .map(|exprs| {
            exprs
                .as_ref()
                .map(|exprs| {
                    let mut positions = HashMap::new();
                    for (index, chunk) in rows.chunks().enumerate() {
                        for (row, key) in collated_keys(exprs, chunk)?.into_iter().enumerate() {
                            if let Some(key) = key {
                                positions.entry(key).or_insert(index * STANDARD_VECTOR_SIZE + row);
                            }
                        }
                    }
                    Ok(positions)
                })
                .transpose()
        })
        .collect::<Result<_>>()?;
    let mut seen = vec![HashMap::<ArtKey, Target>::new(); targets.len()];
    let mut split = SplitInput {
        conflicts: Vec::new(),
        inserts: Vec::new(),
        repeated: false,
    };
    for (index, chunk) in input.iter().enumerate() {
        let chunk_keys = targets
            .iter()
            .zip(&action.collated_keys)
            .map(|(key, exprs)| match exprs {
                Some(exprs) => Ok(collated_keys(exprs, chunk)?
                    .into_iter()
                    .map(|key| key.map(ArtKey::from_bytes))
                    .collect()),
                None => keys_of(key, chunk),
            })
            .collect::<Result<Vec<_>>>()?;
        for row in 0..chunk.len() {
            let row_keys: Vec<Option<&ArtKey>> = chunk_keys
                .iter()
                .map(|keys| keys.get(row).and_then(Option::as_ref))
                .collect();
            let repeated = row_keys
                .iter()
                .zip(&seen)
                .find_map(|(key, seen)| seen.get((*key)?).copied());
            if let Some(target) = repeated {
                if action.do_update {
                    split.conflicts.push((target, (index, row)));
                    split.repeated = true;
                }
                continue;
            }
            let mut position = None;
            for (t, key) in row_keys.iter().enumerate() {
                if let (Some(key), None) = (key, position) {
                    position = match &collated[t] {
                        Some(positions) => positions.get(key.as_bytes()).copied(),
                        None => keys[indexes[t]].get(key)?,
                    };
                }
            }
            let target = match position {
                Some(position) => {
                    let target = Target::Stored(position);
                    if action.do_update {
                        split.conflicts.push((target, (index, row)));
                    }
                    target
                }
                None => {
                    split.inserts.push((index, row));
                    Target::New(split.inserts.len() - 1)
                }
            };
            for (key, seen) in row_keys.iter().zip(&mut seen) {
                if let Some(key) = key {
                    seen.insert((*key).clone(), target);
                }
            }
        }
    }
    Ok(split)
}

/// The new contents of the rows that DO UPDATE changes. The expressions read the row of the table, as the rows of the
/// input before this one left it, followed by the input row.
fn updated_rows(
    table: &TableCatalogEntry,
    action: &OnConflict,
    rows: &ColumnDataCollection,
    input: &[&DataChunk],
    split: &SplitInput,
) -> Result<Updated> {
    let types = table.types();
    let column_count = types.len();
    let mut updated = Updated {
        rows: ColumnDataCollection::new(types.clone()),
        latest: Vec::new(),
        places: split.repeated.then(HashMap::new),
    };
    if split.conflicts.is_empty() {
        return Ok(updated);
    }
    let both: Vec<_> = types.iter().chain(&types).cloned().collect();
    let stored: Vec<&DataChunk> = rows.chunks().collect();
    let check_keys = split.repeated && action.set_columns.iter().any(|c| action.targets[0].contains(c));
    for round in rounds(action, split, column_count) {
        for batch in round.chunks(STANDARD_VECTOR_SIZE) {
            let mut chunk = DataChunk::with_capacity(&both, batch.len());
            let current = batch.iter().map(|index| {
                let (target, _) = split.conflicts[*index];
                updated.find(target).unwrap_or_else(|| match target {
                    Target::Stored(position) => {
                        (stored[position / STANDARD_VECTOR_SIZE], position % STANDARD_VECTOR_SIZE)
                    }
                    Target::New(index) => {
                        let (chunk, row) = split.inserts[index];
                        (input[chunk], row)
                    }
                })
            });
            copy_rows(current, &mut chunk, 0);
            let excluded = batch.iter().map(|index| {
                let (_, (chunk, row)) = split.conflicts[*index];
                (input[chunk], row)
            });
            copy_rows(excluded, &mut chunk, column_count);
            chunk.set_len(batch.len());
            let mut changes: Vec<usize> = batch.to_vec();
            if let Some(condition) = &action.condition {
                // (before the new values, as they may fail on the rows it leaves out)
                let condition = execute(condition, &chunk)?.to_unified(chunk.len());
                let met: Vec<u32> = (0..chunk.len())
                    .filter(|row| condition.is_valid(*row) && condition.data::<bool>()[condition.sel.get(*row)])
                    .map(|row| row as u32)
                    .collect();
                if met.is_empty() {
                    continue;
                }
                changes = met.iter().map(|row| batch[*row as usize]).collect();
                chunk.slice(&SelectionVector::from_vec(met), changes.len());
                chunk.flatten();
            }
            let sets = action
                .set_expressions
                .iter()
                .map(|e| execute(e, &chunk))
                .collect::<Result<Vec<_>>>()?;
            let mut columns = chunk.into_columns();
            let excluded = DataChunk::from_columns(columns.split_off(column_count), changes.len());
            for (set, column) in sets.into_iter().zip(&action.set_columns) {
                columns[*column] = set;
            }
            let output = DataChunk::from_columns(columns, changes.len());
            if check_keys && target_keys(table, action, &output)? != target_keys(table, action, &excluded)? {
                return Err(Error::new(
                    ErrorKind::InvalidInput,
                    "ON CONFLICT DO UPDATE cannot change the columns of the conflict target when several rows of the \
                     INSERT have the same key",
                ));
            }
            let first_row = updated.rows.len();
            updated.rows.append(&output);
            for (row, index) in changes.into_iter().enumerate() {
                let (target, input) = split.conflicts[index];
                updated.set(target, input, first_row + row);
            }
        }
    }
    Ok(updated)
}

/// The conflicts, by their places in [`SplitInput::conflicts`], in groups that can be updated at once: one group unless
/// an update reads what an earlier one of the same row changed.
fn rounds(action: &OnConflict, split: &SplitInput, column_count: usize) -> Vec<Vec<usize>> {
    let mut reads_changes = false;
    for expression in action.set_expressions.iter().chain(&action.condition) {
        expression.walk(&mut |e| {
            if let BoundExprKind::Reference(column) = e.kind {
                reads_changes |= column < column_count && action.set_columns.contains(&column);
            }
        });
    }
    if !split.repeated || !reads_changes {
        return vec![(0..split.conflicts.len()).collect()];
    }
    let mut rounds: Vec<Vec<usize>> = Vec::new();
    let mut updates: HashMap<Target, usize> = HashMap::new();
    for (index, (target, _)) in split.conflicts.iter().enumerate() {
        let round = updates.entry(*target).or_default();
        if *round == rounds.len() {
            rounds.push(Vec::new());
        }
        rounds[*round].push(index);
        *round += 1;
    }
    rounds
}

/// The keys of the conflict target of DO UPDATE, as [`split_input`] compares them.
fn target_keys(table: &TableCatalogEntry, action: &OnConflict, chunk: &DataChunk) -> Result<Vec<Option<ArtKey>>> {
    match &action.collated_keys[0] {
        Some(exprs) => Ok(collated_keys(exprs, chunk)?
            .into_iter()
            .map(|key| key.map(ArtKey::from_bytes))
            .collect()),
        None => keys_of(&table.keys()[index_of(table, &action.targets[0])], chunk),
    }
}

/// The collated keys of the rows of `chunk`, a row of the table: none for a row with a NULL among them.
fn collated_keys(exprs: &[crate::planner::expression::BoundExpr], chunk: &DataChunk) -> Result<Vec<Option<Vec<u8>>>> {
    let vectors = exprs.iter().map(|e| execute(e, chunk)).collect::<Result<Vec<_>>>()?;
    let mut keys: Vec<Option<Vec<u8>>> = vec![Some(Vec::new()); chunk.len()];
    for vector in &vectors {
        let values = crate::function::aggregates::value_keys(vector, chunk.len())?;
        for (row, (key, value)) in keys.iter_mut().zip(values).enumerate() {
            if !vector.is_valid(row) {
                *key = None;
            } else if let Some(key) = key {
                key.extend_from_slice(&(value.len() as u64).to_le_bytes());
                key.extend(value);
            }
        }
    }
    Ok(keys)
}
