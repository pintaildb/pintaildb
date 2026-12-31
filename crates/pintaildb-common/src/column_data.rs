// Ported from cpp-baseline/src/common/types/column/column_data_collection.cpp @ rust-port-baseline
//
// This is the in-memory allocator variant (`ColumnDataAllocatorType::IN_MEMORY_ALLOCATOR`).
// Spilling through the buffer manager comes with the storage engine (Phase 9).

use crate::STANDARD_VECTOR_SIZE;
use crate::types::LogicalType;
use crate::value::Value;
use crate::vector::{DataChunk, StringCopy};
use std::fmt;
use std::sync::atomic::{AtomicUsize, Ordering};

/// An append-only, chunked, columnar buffer of rows (`ColumnDataCollection`). Results, CTEs and
/// in-memory tables are materialized into one. Appended data is copied, so the collection owns
/// everything it holds; scans borrow chunks without copying.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ColumnDataCollection {
    types: Vec<LogicalType>,
    chunks: Vec<DataChunk>,
    count: usize,
}

/// The rows of several collections one after another, as one collection whose chunks are all full but the last: where
/// the rows of each of its chunks come from, so that the chunks can be made apart from each other, on threads
/// ([`Self::build`]), and then put together ([`Self::finish`]).
#[derive(Debug)]
pub struct Concat {
    types: Vec<LogicalType>,
    parts: Vec<ColumnDataCollection>,
    /// for each chunk: the pieces it is of, as (part, chunk of the part, first row, rows)
    pieces: Vec<Vec<(usize, usize, usize, usize)>>,
}

impl Concat {
    pub fn new(types: Vec<LogicalType>, parts: Vec<ColumnDataCollection>) -> Self {
        let mut pieces: Vec<Vec<(usize, usize, usize, usize)>> = Vec::new();
        let mut filled = STANDARD_VECTOR_SIZE;
        for (part, collection) in parts.iter().enumerate() {
            assert_eq!(collection.types, types, "concatenated collections have different types");
            for (index, chunk) in collection.chunks.iter().enumerate() {
                let mut done = 0;
                while done < chunk.len() {
                    if filled == STANDARD_VECTOR_SIZE {
                        pieces.push(Vec::new());
                        filled = 0;
                    }
                    let n = (chunk.len() - done).min(STANDARD_VECTOR_SIZE - filled);
                    pieces.last_mut().expect("just pushed").push((part, index, done, n));
                    done += n;
                    filled += n;
                }
            }
        }
        Self { types, parts, pieces }
    }

    /// How many chunks the rows make.
    pub fn chunk_count(&self) -> usize {
        self.pieces.len()
    }

    /// Chunk `index`: a chunk of a part that it is all of, shared, and else its rows copied, with long strings left
    /// where they are: the chunk keeps the string buffers of the parts' chunks alive ([`StringCopy::Reference`]), which
    /// hold them anyway until the parts go, so copying their bytes again would only take more memory for a while.
    pub fn build(&self, index: usize) -> DataChunk {
        let pieces = &self.pieces[index];
        if let [(part, chunk, 0, rows)] = pieces[..] {
            let source = &self.parts[part].chunks[chunk];
            if rows == source.len() {
                return source.clone();
            }
        }
        let mut target = DataChunk::with_room(&self.types);
        let mut offset = 0;
        for &(part, chunk, first, rows) in pieces {
            let source = &self.parts[part].chunks[chunk];
            for (column, source) in target.columns_mut().iter_mut().zip(source.columns()) {
                column.copy_range_from(source, first, rows, offset, StringCopy::Reference);
            }
            offset += rows;
        }
        target.set_len(offset);
        target
    }

    /// The collection of `chunks`, [`Self::build`] of each chunk in its order.
    pub fn finish(self, chunks: Vec<DataChunk>) -> ColumnDataCollection {
        assert_eq!(chunks.len(), self.pieces.len(), "a chunk of the rows is missing");
        ColumnDataCollection::from_chunks(self.types, chunks)
    }
}

/// Hands out chunk indexes to threads scanning the same collection
/// (`ColumnDataParallelScanState`).
#[derive(Debug, Default)]
pub struct ParallelScanState {
    next: AtomicUsize,
}

impl ColumnDataCollection {
    pub fn new(types: Vec<LogicalType>) -> Self {
        Self {
            types,
            chunks: Vec::new(),
            count: 0,
        }
    }

    /// A collection of `chunks`, each of them full but the last one, which finding a row relies on.
    pub fn from_chunks(types: Vec<LogicalType>, chunks: Vec<DataChunk>) -> Self {
        let count = chunks.iter().map(DataChunk::len).sum();
        assert!(
            chunks
                .iter()
                .rev()
                .skip(1)
                .all(|chunk| chunk.len() == STANDARD_VECTOR_SIZE),
            "a chunk before the last one isn't full"
        );
        Self { types, chunks, count }
    }

    pub fn types(&self) -> &[LogicalType] {
        &self.types
    }

    pub fn column_count(&self) -> usize {
        self.types.len()
    }

    /// Rows in the collection (`Count`).
    pub fn len(&self) -> usize {
        self.count
    }

    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    pub fn chunk_count(&self) -> usize {
        self.chunks.len()
    }

    /// Appends the rows of `chunk`, topping up the last chunk before starting a new one.
    pub fn append(&mut self, chunk: &DataChunk) {
        self.append_with(chunk, StringCopy::Deep);
    }

    /// [`Self::append`], with the strings left in the buffers of `chunk`, which the collection then
    /// keeps alive: for a collection that only cuts rows into chunks (the row group a scan read).
    pub fn append_shared(&mut self, chunk: &DataChunk) {
        assert_eq!(chunk.types(), self.types, "appended chunk has the wrong types");
        let mut done = 0;
        // a partial last chunk is topped up by copying
        if let Some(last) = self.partial_last() {
            let filled = last.len();
            let n = chunk.len().min(STANDARD_VECTOR_SIZE - filled);
            for (column, source) in last.columns_mut().iter_mut().zip(chunk.columns()) {
                column.copy_range_from(source, 0, n, filled, StringCopy::Reference);
            }
            last.set_len(filled + n);
            done = n;
        }
        // the rest is cut into chunks that share the values of `chunk` where they can; a chunk that fits as it is
        // is taken whole, as a clone that shares its vectors (writes to them copy first), without the copy of its
        // fixed-size values a range makes
        while done < chunk.len() {
            let n = (chunk.len() - done).min(STANDARD_VECTOR_SIZE);
            if done == 0 && n == chunk.len() {
                self.chunks.push(chunk.clone());
            } else {
                self.chunks.push(chunk.range(done, n));
            }
            done += n;
        }
        self.count += chunk.len();
    }

    /// [`Self::append`] of a chunk that an operator passes on and nobody writes to again: shared, where that keeps
    /// little alive that is not a row of it. A chunk with few rows, or whose vectors select from others, is copied:
    /// it can be what a filter left of much larger buffers.
    pub fn append_dense(&mut self, chunk: &DataChunk) {
        let flat = |column: &crate::vector::Vector| column.vector_type() == crate::vector::VectorType::Flat;
        if chunk.len() >= STANDARD_VECTOR_SIZE / 2 && chunk.columns().iter().all(flat) {
            self.append_shared(chunk);
        } else {
            self.append(chunk);
        }
    }

    /// The last chunk, if it is partial, made one that rows can be copied into: [`Self::append_shared`] keeps a chunk
    /// as it came, with the capacity it had, which may be its rows only, and with vectors that need not be flat. Its
    /// rows then go into a chunk of a full vector's capacity, their strings still where they are, and its vectors are
    /// made flat.
    fn partial_last(&mut self) -> Option<&mut DataChunk> {
        let last = self
            .chunks
            .last_mut()
            .filter(|last| last.len() < STANDARD_VECTOR_SIZE)?;
        let filled = last.len();
        if last.capacity() < STANDARD_VECTOR_SIZE {
            let mut full = DataChunk::with_room(&self.types);
            for (column, source) in full.columns_mut().iter_mut().zip(last.columns()) {
                column.copy_range_from(source, 0, filled, 0, StringCopy::Reference);
            }
            full.set_len(filled);
            *last = full;
        }
        for column in last.columns_mut() {
            if column.vector_type() != crate::vector::VectorType::Flat {
                column.flatten(filled);
            }
        }
        Some(last)
    }

    fn append_with(&mut self, chunk: &DataChunk, strings: StringCopy) {
        assert_eq!(chunk.types(), self.types, "appended chunk has the wrong types");
        let mut done = 0;
        while done < chunk.len() {
            if self.partial_last().is_none() {
                self.chunks.push(DataChunk::with_room(&self.types));
            }
            let target = self.chunks.last_mut().expect("just ensured");
            let offset = target.len();
            let n = (chunk.len() - done).min(STANDARD_VECTOR_SIZE - offset);
            for (column, source) in target.columns_mut().iter_mut().zip(chunk.columns()) {
                column.copy_range_from(source, done, n, offset, strings);
            }
            target.set_len(offset + n);
            done += n;
        }
        self.count += chunk.len();
    }

    /// Rows `start..end` as a collection of their own that shares their chunks, where both are where chunks
    /// start (or `end` the end): `None` elsewhere.
    pub fn shared_range(&self, start: usize, end: usize) -> Option<Self> {
        let aligned = |at: usize| at.is_multiple_of(STANDARD_VECTOR_SIZE);
        if !aligned(start) || !(aligned(end) || end == self.count) || start > end || end > self.count {
            return None;
        }
        // every chunk but the last is full
        let chunks = self.chunks[start / STANDARD_VECTOR_SIZE..end.div_ceil(STANDARD_VECTOR_SIZE)].to_vec();
        Some(Self {
            types: self.types.clone(),
            chunks,
            count: end - start,
        })
    }

    /// Drops the rows after the first `count`, which undoes appends.
    pub fn truncate(&mut self, count: usize) {
        if count >= self.count {
            return;
        }
        self.chunks.truncate(count.div_ceil(STANDARD_VECTOR_SIZE));
        if let Some(last) = self.chunks.last_mut() {
            let rest = count % STANDARD_VECTOR_SIZE;
            if rest != 0 {
                last.set_len(rest);
            }
        }
        self.count = count;
    }

    /// Appends every row of `other` (`Append(const ColumnDataCollection &)`).
    pub fn append_collection(&mut self, other: &ColumnDataCollection) {
        for chunk in &other.chunks {
            self.append(chunk);
        }
    }

    /// Moves the chunks of `other` to the end of this collection (`Combine`). Every chunk but the
    /// last one is full, which finding a row relies on, so they are copied unless this
    /// collection ends on a full chunk.
    pub fn combine(&mut self, other: ColumnDataCollection) {
        assert_eq!(other.types, self.types, "combined collections have different types");
        if !self.count.is_multiple_of(STANDARD_VECTOR_SIZE) {
            self.append_collection(&other);
            return;
        }
        self.count += other.count;
        self.chunks.extend(other.chunks);
    }

    /// Moves the chunks of `other` to the end of this collection as they are, partial ones too: for a collection whose
    /// rows are only read chunk by chunk, as [`Self::get_value`] and [`Self::shared_range`] can't find a row in it.
    pub fn append_chunks(&mut self, other: ColumnDataCollection) {
        assert_eq!(other.types, self.types, "combined collections have different types");
        self.count += other.count;
        self.chunks.extend(other.chunks);
    }

    /// The chunk at `index` (`FetchChunk`).
    pub fn chunk(&self, index: usize) -> &DataChunk {
        &self.chunks[index]
    }

    /// Makes every vector of every chunk flat, for readers of the values of flat vectors: [`Self::append_shared`]
    /// keeps the vectors it is given, dictionaries too.
    pub fn flatten(&mut self) {
        for chunk in &mut self.chunks {
            let count = chunk.len();
            for column in chunk.columns_mut() {
                if column.vector_type() != crate::vector::VectorType::Flat {
                    column.flatten(count);
                }
            }
        }
    }

    /// The chunks in order (`Chunks()`).
    pub fn chunks(&self) -> impl Iterator<Item = &DataChunk> {
        self.chunks.iter()
    }

    /// The chunks restricted to `column_ids`, in that order (`Chunks(column_ids)`).
    pub fn scan_columns<'a>(&'a self, column_ids: &'a [usize]) -> impl Iterator<Item = DataChunk> + 'a {
        self.chunks.iter().map(move |chunk| {
            let columns = column_ids.iter().map(|&c| chunk.column(c).clone()).collect();
            DataChunk::from_columns(columns, chunk.len())
        })
    }

    /// The next unscanned chunk for this thread, or `None` when every chunk has been claimed.
    pub fn scan_parallel(&self, state: &ParallelScanState) -> Option<&DataChunk> {
        self.chunks.get(state.next.fetch_add(1, Ordering::Relaxed))
    }

    /// The value at `column` of row `row` (`GetValue`).
    pub fn get_value(&self, column: usize, row: usize) -> Value {
        assert!(row < self.count, "row {row} out of range ({} rows)", self.count);
        self.chunks[row / STANDARD_VECTOR_SIZE].get_value(column, row % STANDARD_VECTOR_SIZE)
    }

    /// One row as values.
    pub fn row(&self, row: usize) -> Vec<Value> {
        (0..self.types.len()).map(|c| self.get_value(c, row)).collect()
    }

    /// Removes every row (`Reset`).
    pub fn reset(&mut self) {
        self.chunks.clear();
        self.count = 0;
    }

    /// Compares two results row by row (`ResultEquals`), sorting rows first unless `ordered`.
    /// Returns a description of the first difference.
    pub fn result_equals(left: &Self, right: &Self, ordered: bool) -> Result<(), String> {
        if left.types.len() != right.types.len() {
            return Err(format!(
                "Column count mismatch ({} vs {})",
                left.types.len(),
                right.types.len()
            ));
        }
        if left.count != right.count {
            return Err(format!("Row count mismatch ({} vs {})", left.count, right.count));
        }
        let render = |c: &Self| -> Vec<Vec<String>> {
            let mut rows: Vec<Vec<String>> = (0..c.count)
                .map(|r| {
                    c.row(r)
                        .iter()
                        .map(|v| v.try_to_string().unwrap_or_else(|_| format!("{:?}", v.data())))
                        .collect()
                })
                .collect();
            if !ordered {
                rows.sort();
            }
            rows
        };
        let (l, r) = (render(left), render(right));
        match l.iter().zip(&r).position(|(a, b)| a != b) {
            None => Ok(()),
            Some(i) => Err(format!(
                "Row {i} differs: [{}] vs [{}]",
                l[i].join(", "),
                r[i].join(", ")
            )),
        }
    }
}

impl fmt::Display for ColumnDataCollection {
    /// A debugging dump (`ToString`).
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(
            f,
            "Column Data Collection [{} Columns, {} Rows, {} Chunks]",
            self.types.len(),
            self.count,
            self.chunks.len()
        )?;
        for chunk in &self.chunks {
            write!(f, "{chunk}")?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vector::{SelectionVector, Vector};

    /// The chunks a concatenation builds are those that combining the parts one after another gives: of parts that end
    /// on partial chunks, of empty parts, and of a part of full chunks only.
    #[test]
    fn concat_is_combine() {
        for sizes in [
            vec![1000, 3000, 7, 0, 2048, 5000],
            vec![2048, 4096],
            vec![0],
            vec![3, 2045, 1],
        ] {
            let parts: Vec<ColumnDataCollection> = sizes
                .iter()
                .scan(0i64, |first, &rows| {
                    let mut part = ColumnDataCollection::new(vec![LogicalType::BIGINT, LogicalType::VARCHAR]);
                    let mut done = 0;
                    while done < rows {
                        let n = (rows - done).min(700);
                        let mut chunk = DataChunk::new(&[LogicalType::BIGINT, LogicalType::VARCHAR]);
                        for row in 0..n {
                            let value = *first + (done + row) as i64;
                            chunk.columns_mut()[0]
                                .set_value(row, &Value::bigint(value))
                                .expect("a BIGINT");
                            chunk.columns_mut()[1]
                                .set_value(row, &Value::varchar(format!("a fairly long string {value}")))
                                .expect("a VARCHAR");
                        }
                        chunk.set_len(n);
                        part.append(&chunk);
                        done += n;
                    }
                    *first += rows as i64;
                    Some(part)
                })
                .collect();
            let mut combined = ColumnDataCollection::new(vec![LogicalType::BIGINT, LogicalType::VARCHAR]);
            for part in &parts {
                combined.append_collection(part);
            }
            let concat = Concat::new(vec![LogicalType::BIGINT, LogicalType::VARCHAR], parts);
            let chunks = (0..concat.chunk_count()).map(|index| concat.build(index)).collect();
            let concatenated = concat.finish(chunks);
            assert_eq!(concatenated.len(), combined.len());
            assert_eq!(concatenated.chunk_count(), combined.chunk_count());
            for row in 0..combined.len() {
                assert_eq!(concatenated.row(row), combined.row(row));
            }
        }
    }

    fn chunk_of(start: i32, n: usize) -> DataChunk {
        let mut chunk = DataChunk::with_capacity(&[LogicalType::INTEGER, LogicalType::VARCHAR], n.max(1));
        for i in 0..n {
            let v = start + i as i32;
            let text = if v % 3 == 0 {
                Value::null(LogicalType::VARCHAR)
            } else {
                Value::varchar(format!("a fairly long string number {v}"))
            };
            chunk.append_row(&[Value::integer(v), text]).unwrap();
        }
        chunk
    }

    /// Dense chunks are shared and sparse or selected ones copied; either way the rows are those of the chunks, and a
    /// chunk written to later does not change them.
    #[test]
    fn dense_appends_keep_their_rows() {
        let mut dense = ColumnDataCollection::new(vec![LogicalType::INTEGER, LogicalType::VARCHAR]);
        let mut copied = dense.clone();
        let mut start = 0;
        for (n, sliced) in [
            (2048, false),
            (1500, false),
            (10, false),
            (2048, true),
            (1024, false),
            (2048, false),
        ] {
            let mut chunk = chunk_of(start, n);
            if sliced {
                let sel = SelectionVector::from_vec((0..n as u32).rev().collect());
                chunk.slice(&sel, n);
            }
            dense.append_dense(&chunk);
            copied.append(&chunk);
            if !sliced {
                chunk.columns_mut()[0].set_value(0, &Value::integer(-1)).unwrap();
                chunk.columns_mut()[1]
                    .set_value(0, &Value::varchar("overwritten"))
                    .unwrap();
            }
            start += n as i32;
        }
        assert_eq!(dense.len(), copied.len());
        let rows = |collection: &ColumnDataCollection| -> Vec<(Value, Value)> {
            let of = |chunk: &DataChunk| -> Vec<(Value, Value)> {
                let value = |column: usize, row: usize| chunk.column(column).get_value(row);
                (0..chunk.len()).map(|row| (value(0, row), value(1, row))).collect()
            };
            collection.chunks().flat_map(of).collect()
        };
        assert_eq!(rows(&dense), rows(&copied));
    }

    #[test]
    fn appends_top_up_a_chunk_kept_with_a_small_capacity() {
        let types = vec![LogicalType::INTEGER, LogicalType::VARCHAR];
        let mut cdc = ColumnDataCollection::new(types.clone());
        // kept whole, with its capacity of 3; then topped up past it, by a flat chunk and a dictionary
        cdc.append_shared(&chunk_of(0, 3));
        cdc.append_shared(&chunk_of(3, 6));
        let mut sliced = chunk_of(9, 4);
        sliced.slice(&SelectionVector::from_vec(vec![0, 1, 2, 3]), 4);
        cdc.append_shared(&sliced);
        // and by a copy, into a chunk kept whole
        cdc.append_shared(&chunk_of(13, 2));
        cdc.append(&chunk_of(15, 5));
        cdc.append_shared(&chunk_of(20, 2 * STANDARD_VECTOR_SIZE));
        assert_eq!(cdc.len(), 20 + 2 * STANDARD_VECTOR_SIZE);
        let expected = chunk_of(0, cdc.len());
        for row in 0..cdc.len() {
            assert_eq!(cdc.get_value(0, row), expected.get_value(0, row), "row {row}");
            assert_eq!(cdc.get_value(1, row), expected.get_value(1, row), "row {row}");
        }
    }

    #[test]
    fn combine_keeps_rows_findable() {
        let types = vec![LogicalType::INTEGER, LogicalType::VARCHAR];
        let mut cdc = ColumnDataCollection::new(types.clone());
        let mut start = 0;
        for n in [1000, STANDARD_VECTOR_SIZE, 3000, 7] {
            let mut part = ColumnDataCollection::new(types.clone());
            part.append(&chunk_of(start, n));
            cdc.combine(part);
            start += n as i32;
        }
        assert_eq!(cdc.len(), start as usize);
        for row in 0..cdc.len() {
            assert_eq!(cdc.get_value(0, row), Value::integer(row as i32));
        }
    }

    #[test]
    fn append_chunks_keeps_partial_chunks() {
        let types = vec![LogicalType::INTEGER, LogicalType::VARCHAR];
        let mut cdc = ColumnDataCollection::new(types.clone());
        let mut start = 0;
        for n in [1000, 3000, 0, 7] {
            let mut part = ColumnDataCollection::new(types.clone());
            part.append(&chunk_of(start, n));
            cdc.append_chunks(part);
            start += n as i32;
        }
        assert_eq!(cdc.len(), start as usize);
        let lengths: Vec<usize> = cdc.chunks().map(DataChunk::len).collect();
        assert_eq!(lengths, [1000, STANDARD_VECTOR_SIZE, 3000 - STANDARD_VECTOR_SIZE, 7]);
        let read = cdc
            .chunks()
            .flat_map(|c| (0..c.len()).map(|row| c.get_value(0, row)).collect::<Vec<_>>());
        assert!(read.eq((0..start).map(Value::integer)));
    }

    #[test]
    fn append_spans_chunks_and_owns_strings() {
        let mut cdc = ColumnDataCollection::new(vec![LogicalType::INTEGER, LogicalType::VARCHAR]);
        let mut start = 0;
        for n in [1000, 1500, 3000] {
            let chunk = chunk_of(start, n);
            cdc.append(&chunk);
            drop(chunk);
            start += n as i32;
        }
        assert_eq!(cdc.len(), 5500);
        assert_eq!(cdc.chunk_count(), 3);
        assert_eq!(cdc.chunk(0).len(), STANDARD_VECTOR_SIZE);
        assert_eq!(cdc.chunk(2).len(), 5500 - 2 * STANDARD_VECTOR_SIZE);
        for row in [0, 1, 2047, 2048, 4000, 5499] {
            let v = row as i32;
            assert_eq!(cdc.get_value(0, row), Value::integer(v));
            let expected = if v % 3 == 0 {
                Value::null(LogicalType::VARCHAR)
            } else {
                Value::varchar(format!("a fairly long string number {v}"))
            };
            assert_eq!(cdc.get_value(1, row), expected);
        }
    }

    #[test]
    fn appends_non_flat_vectors() {
        let mut cdc = ColumnDataCollection::new(vec![LogicalType::BIGINT, LogicalType::VARCHAR]);
        let columns = vec![
            Vector::sequence(LogicalType::BIGINT, 10, 1).unwrap(),
            Vector::constant(&Value::varchar("constant string that is long")),
        ];
        let mut chunk = DataChunk::from_columns(columns, 5);
        chunk.slice(&SelectionVector::from_vec(vec![4, 0]), 2);
        cdc.append(&chunk);
        assert_eq!(
            cdc.row(0),
            [Value::bigint(14), Value::varchar("constant string that is long")]
        );
        assert_eq!(cdc.row(1)[0], Value::bigint(10));
    }

    #[test]
    fn nested_types() {
        let list_ty = LogicalType::list(LogicalType::VARCHAR);
        let mut source = DataChunk::with_capacity(std::slice::from_ref(&list_ty), 3);
        let a = Value::list(
            LogicalType::VARCHAR,
            vec![Value::varchar("x"), Value::varchar("a long list element string")],
        )
        .unwrap();
        source.append_row(std::slice::from_ref(&a)).unwrap();
        source.append_row(&[Value::null(list_ty.clone())]).unwrap();
        let mut cdc = ColumnDataCollection::new(vec![list_ty]);
        cdc.append(&source);
        cdc.append(&source);
        drop(source);
        assert_eq!(cdc.get_value(0, 0), a);
        assert!(cdc.get_value(0, 1).is_null());
        assert_eq!(cdc.get_value(0, 2), a);

        let s = Value::struct_value(vec![("k".into(), Value::integer(1)), ("v".into(), a.clone())]);
        let mut source = DataChunk::with_capacity(&[s.logical_type().clone()], 1);
        source.append_row(std::slice::from_ref(&s)).unwrap();
        let mut cdc = ColumnDataCollection::new(vec![s.logical_type().clone()]);
        cdc.append(&source);
        assert_eq!(cdc.get_value(0, 0), s);
    }

    #[test]
    fn scans_and_comparison() {
        let mut a = ColumnDataCollection::new(vec![LogicalType::INTEGER, LogicalType::VARCHAR]);
        a.append(&chunk_of(0, 3000));
        let state = ParallelScanState::default();
        let mut scanned = 0;
        while let Some(chunk) = a.scan_parallel(&state) {
            scanned += chunk.len();
        }
        assert_eq!(scanned, 3000);
        let only_ints: Vec<DataChunk> = a.scan_columns(&[0]).collect();
        assert_eq!(only_ints[1].column_count(), 1);
        assert_eq!(only_ints[1].get_value(0, 0), Value::integer(2048));

        let mut b = ColumnDataCollection::new(a.types().to_vec());
        b.append(&chunk_of(1500, 1500));
        b.append(&chunk_of(0, 1500));
        assert!(ColumnDataCollection::result_equals(&a, &b, false).is_ok());
        assert!(ColumnDataCollection::result_equals(&a, &b, true).is_err());

        let mut c = a.clone();
        c.combine(b);
        assert_eq!(c.len(), 6000);
        c.reset();
        assert!(c.is_empty());
    }

    #[test]
    fn shared_appends_keep_strings_and_nulls() {
        let mut source = Vector::new(LogicalType::VARCHAR, 5000);
        for row in 0..5000 {
            if row % 7 == 0 {
                source.set_null(row, true);
            } else {
                source.set_str(row, format!("a string longer than twelve bytes {row}").as_bytes());
            }
        }
        let chunk = DataChunk::from_columns(vec![source], 5000);
        let mut shared = ColumnDataCollection::new(vec![LogicalType::VARCHAR]);
        shared.append_shared(&chunk);
        let mut deep = ColumnDataCollection::new(vec![LogicalType::VARCHAR]);
        deep.append(&chunk);
        drop(chunk);
        assert_eq!(shared.len(), 5000);
        for row in [0, 1, 2047, 2048, 4999] {
            assert_eq!(shared.get_value(0, row), deep.get_value(0, row));
        }
        assert!(shared.get_value(0, 2051).is_null());
    }
}
