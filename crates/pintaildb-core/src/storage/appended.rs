// Ported from the appends of cpp-baseline/src/storage/local_storage.cpp and optimistic_data_writer.cpp @ rust-port-baseline
//
//! A table whose rows are parts one after another: rows of another source (a file, or a layer over one), row groups
//! that an append wrote to blocks ahead of a checkpoint (`OptimisticDataWriter`), and rows still in memory. C++ keeps
//! these as the row groups of one `RowGroupCollection`, persistent ones and ones in memory; here each part has its
//! groups, and the table's are theirs in turn. What is in blocks is read from them when a scan needs it, so that an
//! append of more rows than fit in memory goes through.

use super::layered::LayeredTable;
use super::writer::WrittenGroup;
use crate::catalog::{ColumnStatistics, ColumnZone, MAX_ROW_ID, RowIds, ScanColumn, SegmentInfo, TableSource};
use pintaildb_common::column_data::ColumnDataCollection;
use pintaildb_common::types::LogicalType;
use pintaildb_common::vector::{DataChunk, SelectionVector, StringCopy, Vector};
use pintaildb_common::{Result, STANDARD_VECTOR_SIZE};
use std::sync::Arc;

/// A part of an [`AppendedTable`].
#[derive(Debug, Clone)]
pub enum AppendedPart {
    /// all the rows of a source, in its groups
    Source(Arc<dyn TableSource>),
    /// a row group in blocks
    Written(Arc<WrittenGroup>),
    /// rows in memory, in groups of the table's size
    Memory(Arc<ColumnDataCollection>),
}

#[derive(Debug, Clone)]
pub struct AppendedTable {
    parts: Vec<AppendedPart>,
    /// per group, its part, which group of the part it is, and its rows
    groups: Vec<(usize, usize, usize)>,
    ids: RowIds,
    types: Vec<LogicalType>,
    group_rows: usize,
}

/// Rows `start..end` of `rows`, columns `columns`, as one chunk.
pub fn rows_between(rows: &ColumnDataCollection, start: usize, end: usize, columns: &[usize]) -> DataChunk {
    let count = end - start;
    let types = rows.types();
    let mut vectors: Vec<Vector> = columns
        .iter()
        .map(|c| Vector::new(types[*c].clone(), count.max(1)))
        .collect();
    let mut chunk_index = start / STANDARD_VECTOR_SIZE;
    let mut at = 0;
    while chunk_index * STANDARD_VECTOR_SIZE < end && chunk_index < rows.chunk_count() {
        let chunk = rows.chunk(chunk_index);
        let chunk_start = chunk_index * STANDARD_VECTOR_SIZE;
        let from = start.saturating_sub(chunk_start);
        let to = (end - chunk_start).min(chunk.len());
        if from < to {
            let selection = SelectionVector::from_vec((from as u32..to as u32).collect());
            for (vector, column) in vectors.iter_mut().zip(columns) {
                vector.copy_from(chunk.column(*column), &selection, to - from, at, StringCopy::Deep);
            }
            at += to - from;
        }
        chunk_index += 1;
    }
    DataChunk::from_columns(vectors, count)
}

/// Rows `start..end` of `rows` as a collection of their own.
pub fn collection_between(rows: &ColumnDataCollection, start: usize, end: usize) -> ColumnDataCollection {
    if let Some(shared) = rows.shared_range(start, end) {
        return shared;
    }
    let mut result = ColumnDataCollection::new(rows.types().to_vec());
    let columns: Vec<usize> = (0..rows.types().len()).collect();
    let mut at = start;
    while at < end {
        let next = (at + STANDARD_VECTOR_SIZE).min(end);
        result.append(&rows_between(rows, at, next, &columns));
        at = next;
    }
    result
}

/// Whether `source` has row groups in blocks with rows that only a transaction has ([`MAX_ROW_ID`]).
pub fn has_uncommitted_groups(source: &Arc<dyn TableSource>) -> bool {
    if let Some(appended) = source.as_any().downcast_ref::<AppendedTable>() {
        return appended.parts.iter().any(|part| match part {
            AppendedPart::Source(source) => has_uncommitted_groups(source),
            AppendedPart::Written(group) => group.row_start >= MAX_ROW_ID,
            AppendedPart::Memory(_) => false,
        });
    }
    (source.as_any().downcast_ref::<LayeredTable>()).is_some_and(|layered| has_uncommitted_groups(layered.base()))
}

/// `source` with the rows of those row groups in memory, where a commit gives rows their ids one by one: under a layer,
/// some of them may be gone.
pub fn uncommitted_in_memory(source: &Arc<dyn TableSource>) -> Result<Arc<dyn TableSource>> {
    if !has_uncommitted_groups(source) {
        return Ok(source.clone());
    }
    if let Some(layered) = source.as_any().downcast_ref::<LayeredTable>() {
        let base = uncommitted_in_memory(layered.base())?;
        return Ok(Arc::new(layered.clone().with_base(base)));
    }
    let appended = source
        .as_any()
        .downcast_ref::<AppendedTable>()
        .expect("it has such groups");
    appended.with_parts(|part| match part {
        AppendedPart::Written(group) if group.row_start >= MAX_ROW_ID => {
            Ok(AppendedPart::Memory(Arc::new(appended.rows_of(group)?)))
        }
        AppendedPart::Source(source) => Ok(AppendedPart::Source(uncommitted_in_memory(source)?)),
        part => Ok(part.clone()),
    })
}

/// `source` for a commit to give its rows their ids ([`with_committed_ids`]): of the row groups in blocks that only the
/// transaction has, those that are parts of the table itself stay there.
pub fn ready_to_commit(source: &Arc<dyn TableSource>) -> Result<Arc<dyn TableSource>> {
    match source.as_any().downcast_ref::<AppendedTable>() {
        Some(appended) => appended.with_parts(|part| match part {
            AppendedPart::Source(source) => Ok(AppendedPart::Source(uncommitted_in_memory(source)?)),
            part => Ok(part.clone()),
        }),
        None => uncommitted_in_memory(source),
    }
}

/// `source`, which is [`ready_to_commit`], with ids `ids` for its rows, that those of the transaction have from now on.
/// What changes the table later takes the ids of its source, also the one that the next row gets.
pub fn with_committed_ids(source: &Arc<dyn TableSource>, ids: RowIds) -> Arc<dyn TableSource> {
    if let Some(layered) = source.as_any().downcast_ref::<LayeredTable>() {
        return Arc::new(layered.clone().with_ids(ids));
    }
    let Some(appended) = source.as_any().downcast_ref::<AppendedTable>() else {
        return source.clone();
    };
    let mut position = 0;
    let mut parts = Vec::with_capacity(appended.parts.len());
    for part in &appended.parts {
        parts.push(match part {
            AppendedPart::Written(group) if group.row_start >= MAX_ROW_ID => {
                AppendedPart::Written(Arc::new(group.numbered_from(ids.id(position))))
            }
            AppendedPart::Source(source) if position == 0 && source.as_any().is::<LayeredTable>() => {
                let mut first = ids.clone();
                first.truncate(source.row_count());
                let first = first.with_stored_groups(source.row_ids().stored_groups().to_vec());
                AppendedPart::Source(with_committed_ids(source, first))
            }
            part => part.clone(),
        });
        position += part.rows();
    }
    Arc::new(AppendedTable::new(
        parts,
        ids,
        appended.types.clone(),
        appended.group_rows,
    ))
}

impl AppendedPart {
    pub fn rows(&self) -> usize {
        match self {
            Self::Source(source) => source.row_count(),
            Self::Written(group) => group.rows,
            Self::Memory(rows) => rows.len(),
        }
    }
}

impl AppendedTable {
    /// The same rows, each part being what `change` makes of it.
    fn with_parts(&self, change: impl Fn(&AppendedPart) -> Result<AppendedPart>) -> Result<Arc<dyn TableSource>> {
        let parts = self.parts.iter().map(change).collect::<Result<Vec<_>>>()?;
        Ok(Arc::new(Self::new(
            parts,
            self.ids.clone(),
            self.types.clone(),
            self.group_rows,
        )))
    }

    /// The rows of a row group in blocks.
    fn rows_of(&self, group: &Arc<WrittenGroup>) -> Result<ColumnDataCollection> {
        read_written(group, &self.types, self.group_rows)
    }

    /// Of `parts`, none of which is an `AppendedTable` itself, of a table with rows `ids` and groups of `group_rows`.
    pub fn new(parts: Vec<AppendedPart>, ids: RowIds, types: Vec<LogicalType>, group_rows: usize) -> Self {
        let mut groups = Vec::new();
        for (index, part) in parts.iter().enumerate() {
            match part {
                AppendedPart::Source(source) => {
                    debug_assert!(source.as_any().downcast_ref::<AppendedTable>().is_none());
                    for group in 0..source.group_count() {
                        groups.push((index, group, source.group_rows(group)));
                    }
                }
                AppendedPart::Written(written) => groups.push((index, 0, written.rows)),
                AppendedPart::Memory(rows) => {
                    for (group, start) in (0..rows.len()).step_by(group_rows.max(1)).enumerate() {
                        groups.push((index, group, (rows.len() - start).min(group_rows)));
                    }
                }
            }
        }
        // the row groups a checkpoint keeps as they are: those of a file it has, and those in blocks
        let mut stored = Vec::new();
        let mut position = 0;
        for part in &parts {
            match part {
                AppendedPart::Source(source) => {
                    stored.extend_from_slice(source.row_ids().stored_groups());
                    position += source.row_count();
                }
                AppendedPart::Written(written) => {
                    stored.push((written.row_start, written.rows));
                    position += written.rows;
                }
                AppendedPart::Memory(rows) => position += rows.len(),
            }
        }
        debug_assert_eq!(position, ids.len());
        let ids = ids.with_stored_groups(stored);
        Self {
            parts,
            groups,
            ids,
            types,
            group_rows,
        }
    }

    /// The parts of `source`: itself if it isn't appended to.
    pub fn parts_of(source: &Arc<dyn TableSource>) -> Vec<AppendedPart> {
        match source.as_any().downcast_ref::<AppendedTable>() {
            Some(appended) => appended.parts.clone(),
            None => vec![AppendedPart::Source(source.clone())],
        }
    }

    pub fn parts(&self) -> &[AppendedPart] {
        &self.parts
    }

    /// The row groups in blocks, with the position of the first row of each.
    pub fn written_groups(&self) -> Vec<(usize, Arc<WrittenGroup>)> {
        let mut result = Vec::new();
        let mut position = 0;
        for part in &self.parts {
            match part {
                AppendedPart::Source(source) => position += source.row_count(),
                AppendedPart::Written(written) => {
                    result.push((position, written.clone()));
                    position += written.rows;
                }
                AppendedPart::Memory(rows) => position += rows.len(),
            }
        }
        result
    }

    /// The source in front of the rest, if it is one.
    pub fn base(&self) -> Option<&Arc<dyn TableSource>> {
        match self.parts.first() {
            Some(AppendedPart::Source(source)) => Some(source),
            _ => None,
        }
    }
}

/// Rows `from..to` of a row group, after those of `rows`.
fn append_group(rows: &mut ColumnDataCollection, group: &DataChunk, from: usize, to: usize) {
    let mut at = from;
    while at < to {
        let next = (at + STANDARD_VECTOR_SIZE).min(to);
        let mut part = group.clone();
        part.slice(
            &SelectionVector::from_vec((at as u32..next as u32).collect()),
            next - at,
        );
        rows.append(&part);
        at = next;
    }
}

/// What a transaction has of a table, for its commit ([`rewrite_changed_groups`]).
struct Rewriting<'a> {
    /// the first row that only the transaction has
    first_local: usize,
    group_rows: usize,
    types: &'a [LogicalType],
    write: &'a mut dyn FnMut(&ColumnDataCollection) -> Result<Vec<WrittenGroup>>,
    parts: Vec<AppendedPart>,
    /// how many rows `parts` and `pending` have
    rows: usize,
    /// rows of the transaction to write
    pending: ColumnDataCollection,
}

impl Rewriting<'_> {
    /// The first `count` rows of `pending` go to blocks, or stay in memory where nothing is written ahead.
    fn flush(&mut self, count: usize) -> Result<()> {
        if count == 0 {
            return Ok(());
        }
        let rows = collection_between(&self.pending, 0, count);
        self.pending = collection_between(&self.pending, count, self.pending.len());
        let groups = (self.write)(&rows)?;
        if groups.is_empty() {
            self.parts.push(AppendedPart::Memory(Arc::new(rows)));
        }
        let groups = groups.into_iter().map(|group| AppendedPart::Written(Arc::new(group)));
        self.parts.extend(groups);
        Ok(())
    }

    /// Full row groups, once there are as many as an insert writes together.
    fn flush_full(&mut self) -> Result<()> {
        let together = super::writer::WRITE_BUFFER_ROW_GROUP_COUNT * self.group_rows;
        while self.pending.len() >= together {
            self.flush(together)?;
        }
        Ok(())
    }

    fn keep(&mut self, part: AppendedPart) -> Result<()> {
        self.flush(self.pending.len())?;
        self.rows += part.rows();
        self.parts.push(part);
        Ok(())
    }

    /// Rows in memory: those of the table stay there.
    fn add_rows(&mut self, rows: &Arc<ColumnDataCollection>) -> Result<()> {
        let of_table = self.first_local.saturating_sub(self.rows).min(rows.len());
        if of_table == rows.len() {
            return self.keep(AppendedPart::Memory(rows.clone()));
        }
        if of_table > 0 {
            self.keep(AppendedPart::Memory(Arc::new(collection_between(rows, 0, of_table))))?;
        }
        let mut from = of_table;
        while from < rows.len() {
            let to = (from + self.group_rows).min(rows.len());
            self.pending.append_collection(&collection_between(rows, from, to));
            self.rows += to - from;
            from = to;
            self.flush_full()?;
        }
        Ok(())
    }

    fn add_layered(&mut self, layered: &LayeredTable) -> Result<()> {
        let mut front = 0;
        let mut rows = self.rows;
        while front < layered.group_count() && rows + layered.group_rows(front) <= self.first_local {
            rows += layered.group_rows(front);
            front += 1;
        }
        if front > 0 {
            let base = first_groups(layered.base(), front);
            let layered = layered.clone().with_first_groups(front, base);
            self.keep(AppendedPart::Source(Arc::new(layered)))?;
        }
        let columns: Vec<usize> = (0..self.types.len()).collect();
        for group in front..layered.group_count() {
            let count = layered.group_rows(group);
            if layered.is_unchanged(group)
                && let Some(written) = written_group(layered.base(), group)
                // (it has a column more where an ALTER dropped the last one)
                && written.types() == self.types
            {
                self.keep(AppendedPart::Written(written))?;
                continue;
            }
            let chunk = layered.read_group(group, &columns)?;
            let of_table = self.first_local.saturating_sub(self.rows).min(count);
            if of_table > 0 {
                let mut kept = ColumnDataCollection::new(self.types.to_vec());
                append_group(&mut kept, &chunk, 0, of_table);
                self.keep(AppendedPart::Memory(Arc::new(kept)))?;
            }
            append_group(&mut self.pending, &chunk, of_table, count);
            self.rows += count - of_table;
            self.flush_full()?;
        }
        Ok(())
    }
}

/// Group `group` of `source`, if it is a row group in blocks that only a transaction has.
fn written_group(source: &Arc<dyn TableSource>, group: usize) -> Option<Arc<WrittenGroup>> {
    let appended = source.as_any().downcast_ref::<AppendedTable>()?;
    match &appended.parts[appended.groups[group].0] {
        AppendedPart::Written(written) if written.row_start >= MAX_ROW_ID => Some(written.clone()),
        _ => None,
    }
}

/// The first `count` groups of `source`, which is none with layers.
fn first_groups(source: &Arc<dyn TableSource>, count: usize) -> Arc<dyn TableSource> {
    let Some(appended) = source.as_any().downcast_ref::<AppendedTable>() else {
        return source.clone();
    };
    let mut parts = Vec::new();
    for &(part, inner, rows) in &appended.groups[..count] {
        if inner == 0 {
            parts.push((part, 0));
        }
        parts.last_mut().expect("a part starts with its first group").1 += rows;
    }
    let mut kept = Vec::with_capacity(parts.len());
    let mut total = 0;
    for (part, rows) in parts {
        total += rows;
        kept.push(match &appended.parts[part] {
            AppendedPart::Memory(memory) if rows < memory.len() => {
                AppendedPart::Memory(Arc::new(collection_between(memory, 0, rows)))
            }
            part => part.clone(),
        });
    }
    if let [AppendedPart::Source(source)] = kept.as_slice() {
        return source.clone();
    }
    let mut ids = appended.ids.clone();
    ids.truncate(total);
    Arc::new(AppendedTable::new(
        kept,
        ids,
        appended.types.clone(),
        appended.group_rows,
    ))
}

/// The rows of a table as a commit takes them, whose rows from `first_local` on only its transaction has: `source` and
/// then `storage`, with ids `ids`. Row groups that the transaction wrote to blocks stay as they are, those it changed
/// since are written again (`write`), and so are its rows in memory.
pub fn rewrite_changed_groups(
    source: Option<&Arc<dyn TableSource>>,
    storage: &ColumnDataCollection,
    ids: &RowIds,
    first_local: usize,
    group_rows: usize,
    write: &mut dyn FnMut(&ColumnDataCollection) -> Result<Vec<WrittenGroup>>,
) -> Result<AppendedTable> {
    let types = storage.types().to_vec();
    let mut rewriting = Rewriting {
        first_local,
        group_rows,
        types: &types,
        write,
        parts: Vec::new(),
        rows: 0,
        pending: ColumnDataCollection::new(types.clone()),
    };
    for part in source.iter().flat_map(|source| AppendedTable::parts_of(source)) {
        match &part {
            AppendedPart::Memory(rows) => rewriting.add_rows(rows)?,
            AppendedPart::Source(source) if rewriting.rows + source.row_count() > first_local => {
                match source.as_any().downcast_ref::<LayeredTable>() {
                    Some(layered) => rewriting.add_layered(layered)?,
                    None => rewriting.keep(part)?,
                }
            }
            _ => rewriting.keep(part)?,
        }
    }
    if !storage.is_empty() {
        rewriting.add_rows(&Arc::new(storage.clone()))?;
    }
    rewriting.flush(rewriting.pending.len())?;
    Ok(AppendedTable::new(
        rewriting.parts,
        ids.clone(),
        types.clone(),
        group_rows,
    ))
}

/// The rows of a row group in blocks, of a table with columns of `types`.
pub fn read_written(
    group: &Arc<WrittenGroup>,
    types: &[LogicalType],
    group_rows: usize,
) -> Result<ColumnDataCollection> {
    let ids = RowIds::of_ranges([(group.row_start, group.rows)], group.row_start + group.rows as u64);
    AppendedTable::new(
        vec![AppendedPart::Written(group.clone())],
        ids,
        types.to_vec(),
        group_rows,
    )
    .read_all()
}

impl TableSource for AppendedTable {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn row_count(&self) -> usize {
        self.ids.len()
    }

    fn row_ids(&self) -> RowIds {
        self.ids.clone()
    }

    fn group_count(&self) -> usize {
        self.groups.len()
    }

    fn group_rows(&self, group: usize) -> usize {
        self.groups[group].2
    }

    fn group_vectors(
        &self,
        group: usize,
        columns: &[ScanColumn],
    ) -> Result<Option<Box<dyn crate::catalog::GroupVectors>>> {
        let (part, inner, _) = self.groups[group];
        match &self.parts[part] {
            AppendedPart::Source(source) => source.group_vectors(inner, columns),
            _ => Ok(None),
        }
    }

    fn packed_column(
        &self,
        group: usize,
        column: usize,
        max_entries: usize,
    ) -> Result<Option<crate::catalog::PackedColumn>> {
        let (part, inner, _) = self.groups[group];
        match &self.parts[part] {
            AppendedPart::Source(source) => source.packed_column(inner, column, max_entries),
            _ => Ok(None),
        }
    }

    fn part_starts(&self, group: usize, columns: &[ScanColumn], parts: usize) -> Result<Option<Vec<usize>>> {
        let (part, inner, _) = self.groups[group];
        match &self.parts[part] {
            AppendedPart::Source(source) => source.part_starts(inner, columns, parts),
            _ => Ok(None),
        }
    }

    fn packed_validity(&self, group: usize, column: usize) -> Result<Option<crate::catalog::PackedColumn>> {
        let (part, inner, _) = self.groups[group];
        match &self.parts[part] {
            AppendedPart::Source(source) => source.packed_validity(inner, column),
            _ => Ok(None),
        }
    }

    fn column_place(&self, group: usize, column: usize) -> Result<crate::catalog::ColumnPlace> {
        let (part, inner, _) = self.groups[group];
        match &self.parts[part] {
            AppendedPart::Source(source) => source.column_place(inner, column),
            _ => Ok(crate::catalog::ColumnPlace::Memory),
        }
    }

    fn column_vectors(
        &self,
        group: usize,
        column: &ScanColumn,
    ) -> Result<Option<Box<dyn crate::catalog::ColumnVectors>>> {
        let (part, inner, _) = self.groups[group];
        match &self.parts[part] {
            AppendedPart::Source(source) => source.column_vectors(inner, column),
            _ => Ok(None),
        }
    }

    fn read_group(&self, group: usize, columns: &[usize]) -> Result<DataChunk> {
        let (part, inner, rows) = self.groups[group];
        match &self.parts[part] {
            AppendedPart::Source(source) => source.read_group(inner, columns),
            AppendedPart::Written(written) => {
                let vectors = columns
                    .iter()
                    .map(|column| written.read_column(*column))
                    .collect::<Result<Vec<_>>>()?;
                Ok(DataChunk::from_columns(vectors, rows))
            }
            AppendedPart::Memory(memory) => {
                let start = inner * self.group_rows;
                Ok(rows_between(memory, start, start + rows, columns))
            }
        }
    }

    fn read_all(&self) -> Result<ColumnDataCollection> {
        let columns: Vec<usize> = (0..self.types.len()).collect();
        let mut result = ColumnDataCollection::new(self.types.clone());
        for group in 0..self.groups.len() {
            append_group(
                &mut result,
                &self.read_group(group, &columns)?,
                0,
                self.group_rows(group),
            );
        }
        Ok(result)
    }

    /// Of row groups in blocks alone, theirs; of others, unknown, so that they are worked out from the rows. So are
    /// those of strings, whose bounds a file cuts short, where rows that were in memory until now had them exact.
    fn column_statistics(&self) -> Option<Vec<ColumnStatistics>> {
        use pintaildb_common::types::LogicalTypeId;
        if self
            .types
            .iter()
            .any(|ty| matches!(ty.id(), LogicalTypeId::Varchar | LogicalTypeId::Blob))
        {
            return None;
        }
        let mut groups = Vec::with_capacity(self.parts.len());
        for part in &self.parts {
            match part {
                AppendedPart::Written(group) => groups.push(group.clone()),
                // a table that has no rows in its file says nothing there
                AppendedPart::Source(source) if source.row_count() == 0 => {}
                _ => return None,
            }
        }
        super::writer::written_statistics(&groups)
    }

    fn distinct_states(&self) -> Option<Vec<Option<crate::optimizer::distinct_statistics::DistinctState>>> {
        use crate::optimizer::distinct_statistics::{DistinctState, rows_distinct};
        // `Merge` of each part's: the file's, then those of the rows appended in memory
        let mut result: Option<Vec<Option<DistinctState>>> = None;
        for part in &self.parts {
            let states: Vec<Option<DistinctState>> = match part {
                AppendedPart::Source(source) => source.distinct_states()?,
                AppendedPart::Memory(rows) => (0..self.types.len())
                    .map(|column| rows_distinct(rows, column, &self.types[column]))
                    .collect(),
                AppendedPart::Written(group) => group.distinct()?,
            };
            result = Some(match result {
                None => states,
                Some(merged) => merged
                    .into_iter()
                    .zip(states)
                    .map(|(a, b)| match (a, b) {
                        (Some(mut a), Some(b)) => {
                            a.merge(&b);
                            Some(a)
                        }
                        (a, b) => a.or(b),
                    })
                    .collect(),
            });
        }
        result
    }

    fn zones(&self, column: usize) -> Result<Vec<ColumnZone>> {
        let unknown = || ColumnZone {
            unknown: true,
            ..ColumnZone::default()
        };
        let mut result = Vec::with_capacity(self.groups.len());
        for part in &self.parts {
            match part {
                AppendedPart::Source(source) => result.extend(source.zones(column)?),
                AppendedPart::Written(written) => result.push(written.zone(column)?),
                AppendedPart::Memory(rows) => {
                    result.extend((0..rows.len()).step_by(self.group_rows.max(1)).map(|_| unknown()));
                }
            }
        }
        Ok(result)
    }

    /// Of the rows in memory, what C++ lists of a column in memory: a segment and its validity per row group.
    fn segments(&self, include_info: bool, loaded_only: bool) -> Result<Vec<SegmentInfo>> {
        let mut result = Vec::new();
        let mut group = 0u64;
        for part in &self.parts {
            match part {
                AppendedPart::Source(source) => {
                    for mut segment in source.segments(include_info, loaded_only)? {
                        segment.row_group += group;
                        result.push(segment);
                    }
                    group += source.group_count() as u64;
                }
                AppendedPart::Written(written) => {
                    let buffer = include_info.then(|| written.buffer());
                    result.extend(written.segments(buffer.as_deref(), group)?);
                    group += 1;
                }
                AppendedPart::Memory(rows) => {
                    for start in (0..rows.len()).step_by(self.group_rows.max(1)) {
                        let count = (rows.len() - start).min(self.group_rows) as u64;
                        for (column, ty) in self.types.iter().enumerate() {
                            for (path, segment_type) in [
                                (format!("[{column}]"), ty.to_string()),
                                (format!("[{column}, 0]"), "VALIDITY".to_string()),
                            ] {
                                result.push(SegmentInfo {
                                    row_group: group,
                                    column,
                                    path,
                                    segment: 0,
                                    segment_type,
                                    start: 0,
                                    count,
                                    compression: "Uncompressed",
                                    block_id: -1,
                                    block_offset: 0,
                                    info: None,
                                    additional_blocks: None,
                                });
                            }
                        }
                        group += 1;
                    }
                }
            }
        }
        Ok(result)
    }
}
