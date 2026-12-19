// Ported from cpp-baseline/extension/parquet/parquet_page_index.cpp and the page index parts of parquet_reader.cpp
// (`ParquetReader::PreparePageIndex`) and column_reader.cpp (`VerifyPageAgainstOffsetIndex`)
// @ rust-port-baseline
//
//! The page index of a Parquet file (its ColumnIndex and OffsetIndex): the pages of a row group whose bounds rule
//! out every row a filter on one column is true for are not read. The rows of the pages that may match, intersected
//! over the filtered columns, are what the reader is told to read of the row group.

use super::prefetch::PrefetchFile;
use super::{ParquetScanData, ThriftReader, ThriftValue, statistic_text, try_cast_value};
use crate::catalog::ColumnZone;
use crate::planner::expression::{BoundExpr, BoundExprKind};
use parquet::file::metadata::{ColumnChunkMetaData, ParquetMetaData, RowGroupMetaData};
use pintaildb_common::types::{LogicalType, LogicalTypeId};
use pintaildb_common::value::Value;
use pintaildb_common::{Error, ErrorKind, Result};
use std::sync::Arc;

/// `ParquetPageRowRange`: the rows `[begin, end)` of a row group that may still hold matching rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct RowRange {
    pub begin: u64,
    pub end: u64,
}

/// `PageLocation` of an OffsetIndex.
#[derive(Debug, Clone, Copy)]
struct PageLocation {
    offset: i64,
    compressed_page_size: i64,
    first_row_index: i64,
}

/// The Thrift struct `[offset, offset + length)` of the page index of `input`.
fn index_struct(input: &PrefetchFile, offset: i64, length: i32) -> Option<ThriftValue> {
    let bytes = input.page_index_bytes(u64::try_from(offset).ok()?, u64::try_from(length).ok()?)?;
    ThriftReader { bytes: &bytes, at: 0 }.structure()
}

/// The pages of a column chunk, by its OffsetIndex; `None` where it has none, or it cannot be read.
fn offset_index(input: &PrefetchFile, chunk: &ColumnChunkMetaData) -> Option<Vec<PageLocation>> {
    let (offset, length) = (chunk.offset_index_offset()?, chunk.offset_index_length()?);
    if offset <= 0 || length <= 0 {
        return None;
    }
    let parsed = input.offset_index(offset as u64, || {
        index_struct(input, offset, length)?
            .field(1)?
            .items()
            .iter()
            .map(|location| {
                Some([
                    location.field(1)?.int()?,
                    location.field(2)?.int()?,
                    location.field(3)?.int()?,
                ])
            })
            .collect()
    })?;
    Some(
        parsed
            .iter()
            .map(|&[offset, compressed_page_size, first_row_index]| PageLocation {
                offset,
                compressed_page_size,
                first_row_index,
            })
            .collect(),
    )
}

/// The OffsetIndex of `chunk` as the `parquet` crate keeps it, where it is valid for a row group of `rows` rows.
pub(super) fn arrow_offset_index(
    input: &PrefetchFile,
    chunk: &ColumnChunkMetaData,
    rows: u64,
) -> Option<parquet::file::page_index::offset_index::OffsetIndexMetaData> {
    use parquet::file::page_index::offset_index::{OffsetIndexMetaData, PageLocation as ArrowLocation};
    let locations = offset_index(input, chunk)?;
    if !offset_index_is_valid(&locations, rows, input_len(input), chunk) {
        return None;
    }
    Some(OffsetIndexMetaData {
        page_locations: locations
            .iter()
            .map(|location| {
                Some(ArrowLocation {
                    offset: location.offset,
                    compressed_page_size: i32::try_from(location.compressed_page_size).ok()?,
                    first_row_index: location.first_row_index,
                })
            })
            .collect::<Option<Vec<_>>>()?,
        unencoded_byte_array_data_bytes: None,
    })
}

fn input_len(input: &PrefetchFile) -> u64 {
    parquet::file::reader::Length::len(input)
}

/// `ColumnReader::RegisterPrefetch` with a page index: the byte ranges of `chunk` the rows `ranges` of its row
/// group of `rows` rows are read from, what is before its first data page (the dictionary) and the pages that
/// hold one of them. `None` where it has no OffsetIndex that can be used.
pub(super) fn page_ranges(
    input: &PrefetchFile,
    chunk: &ColumnChunkMetaData,
    rows: u64,
    ranges: &[RowRange],
) -> Option<Vec<(u64, u64)>> {
    let locations = offset_index(input, chunk)?;
    if !offset_index_is_valid(&locations, rows, input_len(input), chunk) {
        return None;
    }
    let chunk_start = chunk_offset(chunk);
    let first_data_page = locations[0].offset as u64;
    let mut result = Vec::new();
    if chunk_start < first_data_page {
        result.push((chunk_start, first_data_page - chunk_start));
    }
    for (page, location) in locations.iter().enumerate() {
        let begin = location.first_row_index as u64;
        let end = locations.get(page + 1).map_or(rows, |next| next.first_row_index as u64);
        // `PageIndexNeedsRows`
        if ranges.iter().any(|range| range.begin < end && begin < range.end) {
            result.push((location.offset as u64, location.compressed_page_size as u64));
        }
    }
    Some(result)
}

/// `ParquetColumnChunkFileOffset`: where a column chunk starts, its dictionary or index page if it has one.
pub(super) fn chunk_offset(chunk: &ColumnChunkMetaData) -> u64 {
    let mut offset = chunk.data_page_offset();
    if let Some(dictionary) = chunk.dictionary_page_offset() {
        offset = offset.min(dictionary);
    }
    if let Some(index) = chunk.index_page_offset() {
        offset = offset.min(index);
    }
    offset.max(0) as u64
}

/// `HasColumnIndex` and `HasOffsetIndex`.
fn has_page_index(chunk: &ColumnChunkMetaData) -> bool {
    let positive =
        |offset: Option<i64>, length: Option<i32>| offset.is_some_and(|o| o > 0) && length.is_some_and(|l| l > 0);
    positive(chunk.column_index_offset(), chunk.column_index_length())
        && positive(chunk.offset_index_offset(), chunk.offset_index_length())
}

/// `ParquetPageIndexUtils::OffsetIndexIsValid`: consecutive pages that start at the first row and lie inside the
/// byte range of their own column chunk.
fn offset_index_is_valid(locations: &[PageLocation], rows: u64, file_size: u64, chunk: &ColumnChunkMetaData) -> bool {
    if locations.first().is_none_or(|first| first.first_row_index != 0) {
        return false;
    }
    let mut begin = chunk.data_page_offset();
    if let Some(dictionary) = chunk.dictionary_page_offset().filter(|offset| *offset >= 4) {
        begin = begin.min(dictionary);
    }
    if begin < 0 || chunk.compressed_size() < 0 {
        return false;
    }
    let end = begin as u64 + chunk.compressed_size() as u64;
    let begin = begin as u64;
    for (at, location) in locations.iter().enumerate() {
        if location.offset <= 0 || location.compressed_page_size <= 0 || location.first_row_index < 0 {
            return false;
        }
        let (offset, size) = (location.offset as u64, location.compressed_page_size as u64);
        if offset + size > file_size || offset < begin || offset + size > end || location.first_row_index as u64 >= rows
        {
            return false;
        }
        if at > 0 {
            // pages are stored in row order, so both the rows and the bytes have to increase
            let previous = &locations[at - 1];
            if location.first_row_index <= previous.first_row_index
                || offset < previous.offset as u64 + previous.compressed_page_size as u64
            {
                return false;
            }
        }
    }
    true
}

/// `PageRowCount`.
fn page_rows(locations: &[PageLocation], page: usize, rows: u64) -> u64 {
    let begin = locations[page].first_row_index as u64;
    let end = locations.get(page + 1).map_or(rows, |next| next.first_row_index as u64);
    end - begin
}

/// `PagesToRowRanges`.
fn pages_to_row_ranges(locations: &[PageLocation], may_match: &[bool], rows: u64) -> Vec<RowRange> {
    let mut result: Vec<RowRange> = Vec::new();
    for (page, _) in may_match.iter().enumerate().filter(|(_, may)| **may) {
        let begin = locations[page].first_row_index as u64;
        let end = begin + page_rows(locations, page, rows);
        match result.last_mut() {
            // consecutive pages form one range
            Some(last) if last.end == begin => last.end = end,
            _ => result.push(RowRange { begin, end }),
        }
    }
    result
}

/// `IntersectRowRanges`.
fn intersect(left: &[RowRange], right: &[RowRange]) -> Vec<RowRange> {
    let (mut l, mut r) = (0, 0);
    let mut result = Vec::new();
    while l < left.len() && r < right.len() {
        let begin = left[l].begin.max(right[r].begin);
        let end = left[l].end.min(right[r].end);
        if begin < end {
            result.push(RowRange { begin, end });
        }
        if left[l].end < right[r].end {
            l += 1;
        } else {
            r += 1;
        }
    }
    result
}

/// The columns `expr` reads.
pub(super) fn referenced(expr: &BoundExpr, columns: &mut Vec<usize>) {
    if let BoundExprKind::Reference(at) = expr.kind
        && !columns.contains(&at)
    {
        columns.push(at);
    }
    for child in expr.children() {
        referenced(child, columns);
    }
}

/// The conjuncts of `filter` that read one column each, by that column (`ParquetReaderScanState::scan_filters`).
pub(super) fn column_filters(filter: &BoundExpr) -> Vec<(usize, Vec<&BoundExpr>)> {
    fn conjuncts<'a>(expr: &'a BoundExpr, out: &mut Vec<&'a BoundExpr>) {
        match &expr.kind {
            BoundExprKind::Conjunction { and: true, children } => children.iter().for_each(|c| conjuncts(c, out)),
            _ => out.push(expr),
        }
    }
    let mut all = Vec::new();
    conjuncts(filter, &mut all);
    let mut result: Vec<(usize, Vec<&BoundExpr>)> = Vec::new();
    for conjunct in all {
        let mut columns = Vec::new();
        referenced(conjunct, &mut columns);
        let [column] = columns.as_slice() else {
            continue;
        };
        match result.iter_mut().find(|(c, _)| c == column) {
            Some((_, exprs)) => exprs.push(conjunct),
            None => result.push((*column, vec![conjunct])),
        }
    }
    result
}

/// The bytes a bound of a page has to have for its physical type; `None` for byte arrays.
fn fixed_width(descriptor: &parquet::schema::types::ColumnDescriptor) -> Option<usize> {
    use parquet::basic::Type as Physical;
    Some(match descriptor.physical_type() {
        Physical::BOOLEAN => 1,
        Physical::INT32 | Physical::FLOAT => 4,
        Physical::INT64 | Physical::DOUBLE => 8,
        Physical::INT96 => 12,
        Physical::FIXED_LEN_BYTE_ARRAY => usize::try_from(descriptor.type_length()).ok()?,
        Physical::BYTE_ARRAY => return None,
    })
}

/// What the ColumnIndex says of each page of a column chunk (`FilterPages`): `Err` where its bounds cannot be read
/// as the column's type, which makes the page index of the row group unusable.
fn page_zones(
    index: &ThriftValue,
    descriptor: &parquet::schema::types::ColumnDescriptor,
    ty: &LogicalType,
    can_have_nan: bool,
) -> std::result::Result<Vec<Option<ColumnZone>>, ()> {
    let null_pages = index.field(1).map(ThriftValue::items).unwrap_or(&[]);
    let mins = index.field(2).map(ThriftValue::items).unwrap_or(&[]);
    let maxes = index.field(3).map(ThriftValue::items).unwrap_or(&[]);
    let null_counts = index.field(5).map(ThriftValue::items);
    let width = fixed_width(descriptor);
    let float = matches!(ty.id(), LogicalTypeId::Float | LogicalTypeId::Double);
    let mut zones = Vec::with_capacity(null_pages.len());
    for page in 0..null_pages.len() {
        if matches!(null_pages[page], ThriftValue::Bool(true)) {
            // a page that holds only NULL values
            zones.push(Some(ColumnZone {
                has_null: true,
                ..ColumnZone::default()
            }));
            continue;
        }
        let (ThriftValue::Binary(min), ThriftValue::Binary(max)) = (&mins[page], &maxes[page]) else {
            return Err(());
        };
        if width.is_some_and(|width| min.len() != width || max.len() != width) {
            return Err(());
        }
        let bound = |bytes: &[u8]| -> Option<Value> {
            if ty.id() == LogicalTypeId::Varchar && std::str::from_utf8(bytes).is_err() {
                return None;
            }
            try_cast_value(&Value::varchar(statistic_text(descriptor, bytes)?), ty)
        };
        let nulls = null_counts
            .and_then(|counts| counts.get(page))
            .and_then(ThriftValue::int);
        let mut zone = ColumnZone {
            has_null: nulls.is_none_or(|n| n > 0),
            ..ColumnZone::default()
        };
        match (bound(min), bound(max)) {
            (Some(min), Some(max)) => {
                // NaN is left out of the bounds of floats, and is larger than any other value to the C++ baseline
                let max = if float && can_have_nan {
                    match try_cast_value(&Value::varchar("nan"), ty) {
                        Some(nan) => nan,
                        None => {
                            zones.push(None);
                            continue;
                        }
                    }
                } else {
                    max
                };
                zone.min = Some(min);
                zone.max = Some(max);
            }
            _ => zone.unknown = true,
        }
        zones.push(Some(zone));
    }
    Ok(zones)
}

/// The leaves of the file that `scan` reads its filtered columns from, which have a page index if any.
pub(super) struct PageIndexColumns {
    /// by filtered column of the scan: its leaf
    leaves: Vec<Option<usize>>,
}

impl PageIndexColumns {
    pub(super) fn new(scan: &ParquetScanData, metadata: &ParquetMetaData, path: &str, filter: &BoundExpr) -> Self {
        let descr = metadata.file_metadata().schema_descr();
        let mut leaves = vec![None; scan.names.len()];
        let top = super::TopLeaves::of(metadata);
        for (column, _) in column_filters(filter) {
            if column >= scan.names.len() || scan.types[column].is_nested() {
                continue;
            }
            leaves[column] = super::statistics_leaf(scan, metadata, &top, column, path)
                .filter(|&leaf| descr.column(leaf).max_rep_level() == 0);
        }
        Self { leaves }
    }
}

/// `PreparePageIndexInternal`: what of the page index row group `group` reads is read ahead. The page index of the
/// whole file is read once where it fits the accepted column gap `gap`; otherwise the ColumnIndexes of the filter
/// columns are, and with them the OffsetIndexes of the columns the scan reads where the bytes between the two are
/// within the gap.
#[allow(clippy::too_many_arguments)]
fn prefetch_index(
    columns: &PageIndexColumns,
    metadata: &ParquetMetaData,
    group: &RowGroupMetaData,
    filter: &BoundExpr,
    input: &PrefetchFile,
    path: &str,
    gap: u64,
    read_leaves: &[usize],
) -> Result<()> {
    let span = |begin: Option<i64>, length: Option<i32>| match (begin, length) {
        (Some(begin), Some(length)) if begin >= 0 && length > 0 => Some((begin as u64, begin as u64 + length as u64)),
        _ => None,
    };
    let widen = |range: &mut Option<(u64, u64)>, (begin, end): (u64, u64)| {
        *range = Some(range.map_or((begin, end), |(b, e)| (b.min(begin), e.max(end))));
    };
    let mut column_range = None;
    for (column, _) in column_filters(filter) {
        let Some(leaf) = columns.leaves.get(column).copied().flatten() else {
            continue;
        };
        let chunk = group.column(leaf);
        if let (Some(index), Some(_)) = (
            span(chunk.column_index_offset(), chunk.column_index_length()),
            span(chunk.offset_index_offset(), chunk.offset_index_length()),
        ) {
            widen(&mut column_range, index);
        }
    }
    let Some(column_range) = column_range else {
        return Ok(());
    };
    let mut offset_range = None;
    for &leaf in read_leaves {
        let chunk = group.column(leaf);
        if let Some(index) = span(chunk.offset_index_offset(), chunk.offset_index_length()) {
            widen(&mut offset_range, index);
        }
    }
    let file_size = input_len(input);
    if column_range.1 > file_size || offset_range.is_some_and(|(_, end)| end > file_size) {
        // "Page index lies outside the file": `PreparePageIndex` ignores the index, as one that cannot be read
        let _ = path;
        return Ok(());
    }
    // `TryAttachPageIndexBuffer`: the span of the page index of all row groups, worth one read where it is no larger
    // than a coalesced read
    let mut whole = None;
    for row_group in metadata.row_groups() {
        for chunk in row_group.columns() {
            for index in [
                span(chunk.column_index_offset(), chunk.column_index_length()),
                span(chunk.offset_index_offset(), chunk.offset_index_length()),
            ]
            .into_iter()
            .flatten()
            {
                widen(&mut whole, index);
            }
        }
    }
    if let Some((begin, end)) = whole.filter(|&(begin, end)| end > begin && end <= file_size)
        && end - begin <= gap
    {
        input.attach_page_index(begin, end - begin);
        if input.page_index_attached() {
            return Ok(());
        }
    }
    let (index_begin, index_end) = offset_range.map_or(column_range, |(begin, end)| {
        (column_range.0.min(begin), column_range.1.max(end))
    });
    let covered = (column_range.1 - column_range.0) + offset_range.map_or(0, |(begin, end)| end - begin);
    let between = (index_end - index_begin).saturating_sub(covered);
    if between <= gap {
        input.prefetch_page_index(index_begin, index_end - index_begin);
    } else {
        input.prefetch_page_index(column_range.0, column_range.1 - column_range.0);
    }
    Ok(())
}

/// `ParquetReader::PreparePageIndex` of row group `group`: the rows of it that may match `filter`, or `None` where
/// the page index rules no page out (or it is unusable). `file_size` is that of the file `file` at `path`.
#[allow(clippy::too_many_arguments)]
pub(super) fn row_ranges(
    scan: &ParquetScanData,
    columns: &PageIndexColumns,
    metadata: &ParquetMetaData,
    group: &RowGroupMetaData,
    filter: &BoundExpr,
    input: &PrefetchFile,
    path: &str,
    gap: u64,
    read_leaves: &[usize],
) -> Result<Option<Vec<RowRange>>> {
    if !scan.page_pruning.use_page_index || group.num_rows() <= 0 {
        return Ok(None);
    }
    let file_size = input_len(input);
    let rows = group.num_rows() as u64;
    let descr = metadata.file_metadata().schema_descr();
    prefetch_index(columns, metadata, group, filter, input, path, gap, read_leaves)?;
    let mut ranges: Option<Vec<RowRange>> = None;
    let mut any_pruned = false;
    for (column, exprs) in column_filters(filter) {
        let Some(leaf) = columns.leaves.get(column).copied().flatten() else {
            continue;
        };
        let chunk = group.column(leaf);
        if !has_page_index(chunk) {
            continue;
        }
        // a page index that cannot be read is ignored: the row group is read as if it had none
        let (Some(offset), Some(length)) = (chunk.column_index_offset(), chunk.column_index_length()) else {
            continue;
        };
        let Some(index) = index_struct(input, offset, length) else {
            return Ok(None);
        };
        let pages = index.field(1).map(ThriftValue::items).unwrap_or(&[]).len();
        let consistent = |id: i16| index.field(id).map(ThriftValue::items).unwrap_or(&[]).len() == pages;
        if !consistent(2) || !consistent(3) || index.field(5).is_some() && !consistent(5) {
            continue;
        }
        let ty = &scan.types[column];
        // `CanHaveNaN`: a nan_count of the column chunk says, else the scan's option does
        let can_have_nan = chunk
            .statistics()
            .and_then(parquet::file::statistics::Statistics::nan_count_opt)
            .map_or(scan.page_pruning.can_have_nan, |nans| nans != 0);
        let Ok(zones) = page_zones(&index, &descr.column(leaf), ty, can_have_nan) else {
            return Ok(None);
        };
        let may_match: Vec<bool> = zones
            .iter()
            .map(|zone| {
                let Some(zone) = zone else {
                    return true;
                };
                let zone_of = |at: usize| (at == column && !zone.unknown).then(|| zone.clone());
                !exprs
                    .iter()
                    .any(|expr| crate::execution::zone_map::never_true(&zone_of, expr))
            })
            .collect();
        any_pruned |= may_match.iter().any(|may| !may);
        let Some(locations) = offset_index(input, chunk) else {
            return Ok(None);
        };
        if !offset_index_is_valid(&locations, rows, file_size, chunk) || locations.len() != may_match.len() {
            continue;
        }
        let column_ranges = pages_to_row_ranges(&locations, &may_match, rows);
        ranges = Some(match ranges {
            None => column_ranges,
            Some(ranges) => intersect(&ranges, &column_ranges),
        });
    }
    let Some(ranges) = ranges.filter(|_| any_pruned) else {
        return Ok(None);
    };
    if ranges.iter().map(|r| r.end - r.begin).sum::<u64>() == rows {
        return Ok(None);
    }
    if !ranges.is_empty() {
        expect_pages(path, metadata, group, input, file_size, read_leaves, &ranges);
    }
    Ok(Some(ranges))
}

/// What the OffsetIndex says of a data page, which the page is checked against as it is read.
#[derive(Debug)]
pub(super) struct ExpectedPage {
    path: Arc<str>,
    column: Arc<str>,
    page: usize,
    rows: u64,
}

impl ExpectedPage {
    /// `ColumnReader::VerifyPageAgainstOffsetIndex`: the error of a data page, `bytes` from its header on, that holds
    /// another number of values than the rows the OffsetIndex promises.
    pub(super) fn mismatch(&self, bytes: &[u8]) -> Option<String> {
        let values = data_page_values(bytes).filter(|values| *values != self.rows)?;
        let Self {
            path,
            column,
            page,
            rows,
        } = self;
        Some(format!(
            "{OFFSET_INDEX_MISMATCH}{path}\": the OffsetIndex of column \"{column}\" is corrupt. Page {page} should hold \
             {rows} rows according to the index, but holds {values} values. The file can be read without its page index: \
             SET parquet_use_page_index = false"
        ))
    }
}

/// How [`ExpectedPage::mismatch`] starts, by which it is found in what the `parquet` crate makes of it.
const OFFSET_INDEX_MISMATCH: &str = "Failed to read file \"";

/// The error of [`ExpectedPage::mismatch`] in `message`, an error of the `parquet` crate that read the page.
pub(super) fn offset_index_error(message: &str) -> Option<Error> {
    let at = message.find(OFFSET_INDEX_MISMATCH)?;
    let text = &message[at..];
    text.contains("\": the OffsetIndex of column \"")
        .then(|| Error::new(ErrorKind::InvalidInput, text.to_string()))
}

/// Has `input` check the pages the scan reads of the columns it reads, as it reads them: a data page holds one value
/// for each row of it that the OffsetIndex promises.
fn expect_pages(
    path: &str,
    metadata: &ParquetMetaData,
    group: &RowGroupMetaData,
    input: &PrefetchFile,
    file_size: u64,
    read_leaves: &[usize],
    ranges: &[RowRange],
) {
    let descr = metadata.file_metadata().schema_descr();
    let path: Arc<str> = path.into();
    for &leaf in read_leaves {
        let column = descr.column(leaf);
        if column.max_rep_level() != 0 {
            continue;
        }
        let chunk = group.column(leaf);
        let rows = chunk.num_values().max(0) as u64;
        let Some(locations) = offset_index(input, chunk) else {
            continue;
        };
        if !offset_index_is_valid(&locations, group.num_rows().max(0) as u64, file_size, chunk) {
            continue;
        }
        let name: Arc<str> = column.name().into();
        input.expect_pages(locations.iter().enumerate().filter_map(|(page, location)| {
            let begin = location.first_row_index as u64;
            let rows = page_rows(&locations, page, rows);
            let overlaps = ranges.iter().any(|r| r.begin < begin + rows && begin < r.end);
            overlaps.then(|| {
                let expected = ExpectedPage {
                    path: Arc::clone(&path),
                    column: Arc::clone(&name),
                    page,
                    rows,
                };
                (location.offset as u64, expected)
            })
        }));
    }
}

/// The values of the data page whose header `bytes` start with; `None` for other pages, or a header that cannot be
/// read.
fn data_page_values(bytes: &[u8]) -> Option<u64> {
    let header = (ThriftReader { bytes, at: 0 }).structure()?;
    match header.field(1)?.int()? {
        // DATA_PAGE and DATA_PAGE_V2
        0 => Some(header.field(5)?.field(1)?.int()?.max(0) as u64),
        3 => Some(header.field(8)?.field(1)?.int()?.max(0) as u64),
        _ => None,
    }
}
