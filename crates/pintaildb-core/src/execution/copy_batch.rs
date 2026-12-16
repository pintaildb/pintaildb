// Ported from cpp-baseline/src/execution/operator/persistent/copy_batch_slicer.cpp (CopyBatchSlicer),
// cpp-baseline/src/function/copy_function.cpp (CopyFunctionBatchAnalyzer), the batch planning of
// PartitionedCopyHashGroup::Plan in physical_copy_to_file.cpp, and the heap sizes of
// cpp-baseline/src/common/types/row/tuple_data_scatter_gather.cpp (TupleDataCollection::ComputeHeapSizes)
// @ rust-port-baseline

use pintaildb_common::types::{ListEntry, LogicalType, PhysicalType, StringT};
use pintaildb_common::vector::{DataChunk, Vector, VectorType};

/// `CopyFunctionFlushBatchReason`: why a batch was closed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlushReason {
    BatchSize,
    BatchSizeBytes,
    ForcedFlush,
}

impl FlushReason {
    pub fn name(self) -> &'static str {
        match self {
            FlushReason::BatchSize => "BATCH_SIZE",
            FlushReason::BatchSizeBytes => "BATCH_SIZE_BYTES",
            FlushReason::ForcedFlush => "FORCED_FLUSH",
        }
    }
}

/// `CopyFunctionBatchAnalyzer`: the rows and bytes of a batch against the limits of the COPY.
#[derive(Debug, Clone, Copy)]
pub struct BatchLimits {
    pub rows: Option<usize>,
    pub bytes: Option<usize>,
}

impl BatchLimits {
    /// `MeetsFlushCriteria`
    pub fn reached(&self, rows: usize, bytes: usize) -> bool {
        (self.rows.is_none() && self.bytes.is_none())
            || self.rows.is_some_and(|limit| rows >= limit)
            || self.bytes.is_some_and(|limit| bytes >= limit)
    }

    /// `ToReason`
    pub fn reason(&self, rows: usize, bytes: usize) -> FlushReason {
        if (self.rows.is_none() && self.bytes.is_none()) || self.rows.is_some_and(|limit| rows >= limit) {
            FlushReason::BatchSize
        } else if self.bytes.is_some_and(|limit| bytes >= limit) {
            FlushReason::BatchSizeBytes
        } else {
            FlushReason::ForcedFlush
        }
    }
}

/// A planned batch: rows `start..start + count` of chunk `chunk`, for each of its pieces.
#[derive(Debug, Clone, Default)]
pub struct PlannedBatch {
    pub pieces: Vec<(usize, usize, usize)>,
    pub rows: usize,
    pub bytes: usize,
}

/// The batches of `chunks` (`PartitionedCopyHashGroup::Plan`): a batch is closed once it reaches a limit, so it may
/// exceed the row limit by less than one chunk. A run that would cross the byte limit is taken row by row. The last
/// batch may not reach a limit; it is returned last.
pub fn plan_batches(
    chunks: &[DataChunk],
    columns: &[usize],
    sizer: &RowSizer,
    limits: BatchLimits,
) -> Vec<PlannedBatch> {
    let mut batches = Vec::new();
    let mut current = PlannedBatch::default();
    let mut row_sizes = Vec::new();
    for (index, chunk) in chunks.iter().enumerate() {
        let chunk_rows = chunk.len();
        if chunk_rows == 0 {
            continue;
        }
        let sizes = limits.bytes.map(|_| {
            sizer.row_sizes(chunk, columns, &mut row_sizes);
            &row_sizes
        });
        let chunk_bytes = sizes.map_or(0, |sizes| sizes.iter().sum::<usize>());
        let mut sized = false;
        let mut row = 0;
        while row < chunk_rows {
            let start = row;
            let run_rows = chunk_rows - row;
            if !sized
                && run_rows > 1
                && limits
                    .bytes
                    .is_some_and(|limit| current.bytes + chunk_bytes * run_rows / chunk_rows >= limit)
            {
                // the run would cross the byte limit: take its rows by their size
                sized = true;
            }
            if sized {
                let sizes = sizes.expect("a byte limit sizes the rows");
                while row < chunk_rows {
                    current.bytes += sizes[row];
                    current.rows += 1;
                    row += 1;
                    if limits.reached(current.rows, current.bytes) {
                        break;
                    }
                }
            } else {
                current.rows += run_rows;
                current.bytes += chunk_bytes * run_rows / chunk_rows;
                row = chunk_rows;
            }
            current.pieces.push((index, start, row - start));
            if limits.reached(current.rows, current.bytes) {
                batches.push(std::mem::take(&mut current));
            }
        }
    }
    if current.rows > 0 {
        batches.push(current);
    }
    batches
}

/// The bytes a row takes in a `ColumnDataCollection` (`CopyBatchSlicer`): the fixed width of its columns and the
/// heap of the strings and nested values (`TupleDataCollection::ComputeHeapSizes`).
#[derive(Debug, Clone)]
pub struct RowSizer {
    fixed_row_bytes: usize,
    all_constant: bool,
}

impl RowSizer {
    pub fn new(types: &[LogicalType]) -> Self {
        Self {
            fixed_row_bytes: types.iter().map(fixed_row_bytes).sum(),
            all_constant: types.iter().all(is_constant_layout),
        }
    }

    /// The size of every row when no column has a heap (`FixedRowSize`).
    pub fn fixed_row_size(&self) -> Option<usize> {
        self.all_constant.then_some(self.fixed_row_bytes)
    }

    /// The size of each row of `chunk` over `columns`, into `sizes` (`ComputeRowSizes`).
    pub fn row_sizes(&self, chunk: &DataChunk, columns: &[usize], sizes: &mut Vec<usize>) {
        let count = chunk.len();
        sizes.clear();
        sizes.resize(count, self.fixed_row_bytes);
        if self.all_constant {
            return;
        }
        for column in columns.iter().map(|&column| chunk.column(column)) {
            if column.vector_type() == VectorType::Flat {
                heap_sizes(column, count, sizes);
            } else {
                let mut flat = column.clone();
                flat.flatten(count);
                heap_sizes(&flat, count, sizes);
            }
        }
    }
}

/// Column collections store fixed-width struct children without tuple headers (`FixedRowBytes`).
fn fixed_row_bytes(ty: &LogicalType) -> usize {
    match ty.physical_type() {
        PhysicalType::Struct => ty
            .struct_children()
            .iter()
            .map(|(_, child)| fixed_row_bytes(child))
            .sum(),
        physical => physical.size(),
    }
}

/// Whether a value of `ty` has no heap (`TupleDataLayout::AllConstant`).
fn is_constant_layout(ty: &LogicalType) -> bool {
    match ty.physical_type() {
        PhysicalType::Varchar | PhysicalType::List | PhysicalType::Array => false,
        PhysicalType::Struct => ty.struct_children().iter().all(|(_, child)| is_constant_layout(child)),
        _ => true,
    }
}

/// `ValidityBytes::SizeInBytes`
fn validity_bytes(count: usize) -> usize {
    count.div_ceil(8)
}

/// `TupleDataCollection::ComputeHeapSizes` of the rows `0..count` of a flat vector.
fn heap_sizes(vector: &Vector, count: usize, sizes: &mut [usize]) {
    match vector.physical_type() {
        PhysicalType::Varchar => {
            // only strings that are not inlined are stored in the heap
            let strings = vector.data::<StringT>();
            for (row, size) in sizes.iter_mut().enumerate().take(count) {
                if vector.is_valid(row) && !strings[row].is_inlined() {
                    *size += strings[row].len();
                }
            }
        }
        PhysicalType::Struct => {
            for child in vector.struct_children() {
                heap_sizes(child, count, sizes);
            }
        }
        PhysicalType::List => {
            let entries = vector.data::<ListEntry>();
            let ranges: Vec<Vec<(usize, usize)>> = (0..count)
                .map(|row| {
                    if vector.is_valid(row) {
                        sizes[row] += std::mem::size_of::<u64>();
                        vec![(entries[row].offset as usize, entries[row].length as usize)]
                    } else {
                        Vec::new()
                    }
                })
                .collect();
            within_collection(vector.list_child(), &ranges, sizes);
        }
        PhysicalType::Array => {
            let size = vector.logical_type().array_size().unwrap_or(0) as usize;
            let ranges: Vec<Vec<(usize, usize)>> = (0..count)
                .map(|row| {
                    if vector.is_valid(row) {
                        sizes[row] += std::mem::size_of::<u64>();
                        vec![(row * size, size)]
                    } else {
                        Vec::new()
                    }
                })
                .collect();
            within_collection(vector.array_child(), &ranges, sizes);
        }
        _ => {}
    }
}

/// `WithinCollectionComputeHeapSizes`: the heap of the children of each row's list, given as runs of child rows.
fn within_collection(child: &Vector, ranges: &[Vec<(usize, usize)>], sizes: &mut [usize]) {
    let physical = child.physical_type();
    for (row, runs) in ranges.iter().enumerate() {
        let length: usize = runs.iter().map(|(_, length)| length).sum();
        if length == 0 {
            continue;
        }
        let size = &mut sizes[row];
        *size += validity_bytes(length);
        match physical {
            PhysicalType::Varchar => {
                // the string lengths and all the strings
                *size += length * std::mem::size_of::<u32>();
                let strings = child.data::<StringT>();
                for &(offset, run) in runs {
                    for (index, string) in strings.iter().enumerate().skip(offset).take(run) {
                        if child.is_valid(index) {
                            *size += string.len();
                        }
                    }
                }
            }
            PhysicalType::Struct => {}
            PhysicalType::List | PhysicalType::Array => *size += length * std::mem::size_of::<u64>(),
            constant => *size += length * constant.size(),
        }
    }
    match physical {
        PhysicalType::Struct => {
            for grandchild in child.struct_children() {
                within_collection(grandchild, ranges, sizes);
            }
        }
        PhysicalType::List => {
            let entries = child.data::<ListEntry>();
            let combined = combined_runs(ranges, child, |index| {
                (entries[index].offset as usize, entries[index].length as usize)
            });
            within_collection(child.list_child(), &combined, sizes);
        }
        PhysicalType::Array => {
            let size = child.logical_type().array_size().unwrap_or(0) as usize;
            let combined = combined_runs(ranges, child, |index| (index * size, size));
            within_collection(child.array_child(), &combined, sizes);
        }
        _ => {}
    }
}

/// The child rows of the valid lists among the child rows of each row (`CombinedListData`).
fn combined_runs(
    ranges: &[Vec<(usize, usize)>],
    child: &Vector,
    entry: impl Fn(usize) -> (usize, usize),
) -> Vec<Vec<(usize, usize)>> {
    ranges
        .iter()
        .map(|runs| {
            runs.iter()
                .flat_map(|&(offset, run)| offset..offset + run)
                .filter(|&index| child.is_valid(index))
                .map(&entry)
                .filter(|&(_, length)| length > 0)
                .collect()
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use pintaildb_common::value::Value;

    #[test]
    fn nested_row_sizes() {
        // BIGINT, a 256-byte string and STRUCT(x BIGINT, ys BIGINT[]): 48 fixed bytes, the string, and the list
        // length, the child validity and three BIGINTs
        let payload = LogicalType::struct_type(vec![
            ("x".to_string(), LogicalType::BIGINT),
            ("ys".to_string(), LogicalType::list(LogicalType::BIGINT)),
        ]);
        let types = vec![LogicalType::BIGINT, LogicalType::VARCHAR, payload.clone()];
        let mut chunk = DataChunk::new(&types);
        let ys = Value::list(
            LogicalType::BIGINT,
            vec![Value::bigint(1), Value::null(LogicalType::BIGINT), Value::bigint(2)],
        )
        .unwrap();
        chunk
            .append_row(&[
                Value::bigint(1),
                Value::varchar("x".repeat(256)),
                Value::struct_value(vec![("x".to_string(), Value::bigint(1)), ("ys".to_string(), ys)]),
            ])
            .unwrap();
        chunk
            .append_row(&[Value::bigint(2), Value::varchar("short"), Value::null(payload)])
            .unwrap();
        let sizer = RowSizer::new(&types);
        assert_eq!(sizer.fixed_row_size(), None);
        let mut sizes = Vec::new();
        sizer.row_sizes(&chunk, &[0, 1, 2], &mut sizes);
        assert_eq!(sizes, vec![337, 48]);
    }

    #[test]
    fn batches_close_at_the_limits() {
        let types = vec![LogicalType::BIGINT];
        let chunks: Vec<DataChunk> = (0..3)
            .map(|_| {
                let mut chunk = DataChunk::new(&types);
                for i in 0..2048 {
                    chunk.append_row(&[Value::bigint(i)]).unwrap();
                }
                chunk
            })
            .collect();
        let sizer = RowSizer::new(&types);
        assert_eq!(sizer.fixed_row_size(), Some(8));
        // a row limit closes batches at the end of a chunk
        let rows = plan_batches(
            &chunks,
            &[0],
            &sizer,
            BatchLimits {
                rows: Some(1024),
                bytes: None,
            },
        );
        assert_eq!(rows.iter().map(|b| b.rows).collect::<Vec<_>>(), vec![2048, 2048, 2048]);
        // a byte limit closes them at the row that reaches it
        let bytes = plan_batches(
            &chunks,
            &[0],
            &sizer,
            BatchLimits {
                rows: Some(1 << 30),
                bytes: Some(16384),
            },
        );
        assert_eq!(bytes.iter().map(|b| b.rows).collect::<Vec<_>>(), vec![2048, 2048, 2048]);
        let bytes = plan_batches(
            &chunks,
            &[0],
            &sizer,
            BatchLimits {
                rows: Some(1 << 30),
                bytes: Some(10000),
            },
        );
        assert!(
            bytes[..bytes.len() - 1]
                .iter()
                .all(|b| b.rows == 1250 && b.bytes == 10000)
        );
        assert_eq!(bytes.iter().map(|b| b.rows).sum::<usize>(), 6144);
    }
}
