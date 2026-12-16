// Ported from cpp-baseline/extension/parquet/parquet_timestamp.cpp (`ImpalaTimestampToMicroseconds`,
// `ImpalaTimestampToNanoseconds`, `ImpalaTimestampToDate`, `ImpalaTimestampToTimeNs`) and
// cpp-baseline/extension/parquet/parquet_int96.cpp (`Int96AsStructFunction`) @ rust-port-baseline
//
//! INT96 (Impala) timestamps of a Parquet file, from their raw day and nanoseconds. The `parquet` crate turns them
//! into Arrow timestamps with wrapping arithmetic, which neither keeps the day and the nanoseconds apart nor tells
//! a value out of range; C++ reads both from the 12 bytes. So the columns read as INT96 are read again here, a row
//! group at a time, with the crate's column reader, and the rows of each batch are looked up by their file row.

use super::Int96As;
use super::prefetch::PrefetchFile;
use parquet::column::reader::ColumnReaderImpl;
use parquet::data_type::{Int96, Int96Type};
use parquet::file::metadata::ParquetMetaData;
use parquet::file::serialized_reader::SerializedPageReader;
use pintaildb_common::types::{LogicalType, LogicalTypeId};
use pintaildb_common::vector::Vector;
use pintaildb_common::{Error, ErrorKind, Result};
use std::sync::Arc;

const JULIAN_TO_UNIX_EPOCH_DAYS: i64 = 2_440_588;
const MICROSECONDS_PER_DAY: i64 = 86_400_000_000;
const NANOSECONDS_PER_DAY: i64 = 86_400_000_000_000;
const NANOSECONDS_PER_MICRO: i64 = 1_000;

fn out_of_range() -> Error {
    Error::new(ErrorKind::InvalidInput, "Int96 timestamp is out of range")
}

/// The day of the value since the epoch, from its unsigned Julian day.
fn days(raw: &Int96) -> i64 {
    i64::from(raw.data()[2]) - JULIAN_TO_UNIX_EPOCH_DAYS
}

/// The nanoseconds into the day: the first eight bytes, as a signed number.
fn nanoseconds(raw: &Int96) -> i64 {
    let data = raw.data();
    ((u64::from(data[1]) << 32) | u64::from(data[0])) as i64
}

/// `ImpalaTimestampToMicroseconds`: an error where the value does not fit.
fn to_microseconds(raw: &Int96) -> Result<i64> {
    days(raw)
        .checked_mul(MICROSECONDS_PER_DAY)
        .and_then(|day| day.checked_add(nanoseconds(raw) / NANOSECONDS_PER_MICRO))
        .ok_or_else(out_of_range)
}

/// `ImpalaTimestampToNanoseconds`: saturated to -infinity or infinity where the value does not fit.
fn to_nanoseconds(raw: &Int96) -> i64 {
    let days = days(raw);
    let nanoseconds = nanoseconds(raw);
    if days < 0 {
        // don't saturate the minimum value by going past it
        return (days + 1)
            .checked_mul(NANOSECONDS_PER_DAY)
            .zip(nanoseconds.checked_sub(NANOSECONDS_PER_DAY))
            .and_then(|(day, nanoseconds)| day.checked_add(nanoseconds))
            .unwrap_or(-i64::MAX);
    }
    days.checked_mul(NANOSECONDS_PER_DAY)
        .and_then(|day| day.checked_add(nanoseconds))
        .unwrap_or(i64::MAX)
}

/// `ImpalaTimestampToDate`: the Julian day is unsigned, so the day count can lie outside the finite DATE range.
fn to_date(raw: &Int96) -> Result<i32> {
    let days = days(raw);
    if days <= -i64::from(i32::MAX) || days >= i64::from(i32::MAX) {
        return Err(out_of_range());
    }
    Ok(days as i32)
}

/// `ImpalaTimestampToTimeNs`: a TIME_NS within the day, 24:00:00 included (`CheckParquetTime`).
fn to_time_ns(raw: &Int96) -> Result<i64> {
    let nanoseconds = nanoseconds(raw);
    if !(0..=NANOSECONDS_PER_DAY).contains(&nanoseconds) {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            format!("Invalid TIME value {nanoseconds} in Parquet file - TIME values must be within a day"),
        ));
    }
    Ok(nanoseconds)
}

/// The INT96 columns a scan reads of a file, and the row group of each it has read.
pub(super) struct Int96Columns {
    input: PrefetchFile,
    metadata: Arc<ParquetMetaData>,
    /// the first file row of each row group
    starts: Vec<u64>,
    /// for each column of the scan: the leaf column of the file it reads as INT96
    leaves: Vec<Option<usize>>,
    /// for each column of the scan: the row group it holds the values of, NULL as `None`
    loaded: Vec<Option<(usize, Vec<Option<Int96>>)>>,
}

impl Int96Columns {
    /// For the scan's columns `roots` (the root column of the file each reads), those that are INT96 by
    /// `is_int96`; `None` if no column is.
    pub(super) fn new(
        input: PrefetchFile,
        metadata: Arc<ParquetMetaData>,
        roots: &[Option<usize>],
        is_int96: impl Fn(usize) -> bool,
    ) -> Option<Self> {
        let schema = metadata.file_metadata().schema_descr();
        let leaves: Vec<Option<usize>> = roots
            .iter()
            .map(|root| {
                let root = (*root).filter(|&root| is_int96(root))?;
                (0..schema.num_columns()).find(|&leaf| schema.get_column_root_idx(leaf) == root)
            })
            .collect();
        if leaves.iter().all(Option::is_none) {
            return None;
        }
        let starts = metadata
            .row_groups()
            .iter()
            .scan(0u64, |start, group| {
                let at = *start;
                *start += group.num_rows().max(0) as u64;
                Some(at)
            })
            .collect();
        Some(Self {
            input,
            metadata,
            starts,
            loaded: leaves.iter().map(|_| None).collect(),
            leaves,
        })
    }

    pub(super) fn reads(&self, column: usize) -> bool {
        self.leaves.get(column).is_some_and(Option::is_some)
    }

    /// The values of leaf `leaf` in row group `group`, NULL as `None` (`ColumnReader::Read` of the chunk).
    fn read_group(&self, leaf: usize, group: usize) -> Result<Vec<Option<Int96>>> {
        let parquet_error = |e: parquet::errors::ParquetError| Error::new(ErrorKind::InvalidInput, e.to_string());
        let row_group = self.metadata.row_group(group);
        let rows = row_group.num_rows().max(0) as usize;
        let pages = SerializedPageReader::new(Arc::new(self.input.clone()), row_group.column(leaf), rows, None)
            .map_err(parquet_error)?;
        let descriptor = self.metadata.file_metadata().schema_descr().column(leaf);
        let max_definition = descriptor.max_def_level();
        let mut reader = ColumnReaderImpl::<Int96Type>::new(descriptor, Box::new(pages));
        let mut definitions = Vec::with_capacity(rows);
        let mut values = Vec::with_capacity(rows);
        let mut read = 0;
        while read < rows {
            let (records, _, _) = reader
                .read_records(rows - read, Some(&mut definitions), None, &mut values)
                .map_err(parquet_error)?;
            if records == 0 {
                break;
            }
            read += records;
        }
        if max_definition == 0 {
            return Ok(values.into_iter().map(Some).collect());
        }
        let mut values = values.into_iter();
        Ok(definitions
            .iter()
            .map(|&level| if level == max_definition { values.next() } else { None })
            .collect())
    }

    /// The value of the scan's column `column` at file row `row`.
    fn value(&mut self, column: usize, row: u64) -> Result<Option<Int96>> {
        let Some(leaf) = self.leaves[column] else {
            return Ok(None);
        };
        let group = self.starts.partition_point(|&start| start <= row).saturating_sub(1);
        if self.loaded[column].as_ref().is_none_or(|(loaded, _)| *loaded != group) {
            let values = self.read_group(leaf, group)?;
            self.loaded[column] = Some((group, values));
        }
        let (_, values) = self.loaded[column].as_ref().expect("loaded above");
        let at = (row - self.starts[group]) as usize;
        Ok(values.get(at).cloned().flatten())
    }

    /// The rows `rows` (file row numbers) of the scan's column `column`, as `int96_as` reads them into `ty`.
    pub(super) fn vector(
        &mut self,
        column: usize,
        rows: &[u64],
        int96_as: Int96As,
        ty: &LogicalType,
    ) -> Result<Vector> {
        let count = rows.len();
        let mut vector = Vector::new(ty.clone(), count);
        let mut nulls = Vec::new();
        match int96_as {
            Int96As::Struct => {
                debug_assert_eq!(ty.id(), LogicalTypeId::Struct);
                let mut dates = vec![0i32; count];
                let mut times = vec![0i64; count];
                for (at, &row) in rows.iter().enumerate() {
                    match self.value(column, row)? {
                        Some(raw) => {
                            dates[at] = to_date(&raw)?;
                            times[at] = to_time_ns(&raw)?;
                        }
                        None => nulls.push(at),
                    }
                }
                let children = vector.struct_children_mut();
                children[0].data_mut::<i32>()[..count].copy_from_slice(&dates);
                children[1].data_mut::<i64>()[..count].copy_from_slice(&times);
            }
            Int96As::Timestamp | Int96As::TimestampNs => {
                let mut values = vec![0i64; count];
                for (at, &row) in rows.iter().enumerate() {
                    match self.value(column, row)? {
                        Some(raw) if int96_as == Int96As::Timestamp => values[at] = to_microseconds(&raw)?,
                        Some(raw) => values[at] = to_nanoseconds(&raw),
                        None => nulls.push(at),
                    }
                }
                vector.data_mut::<i64>()[..count].copy_from_slice(&values);
            }
        }
        for at in nulls {
            vector.set_null(at, true);
        }
        Ok(vector)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raw(julian: u32, nanoseconds: i64) -> Int96 {
        let mut value = Int96::new();
        value.set_data(nanoseconds as u64 as u32, ((nanoseconds as u64) >> 32) as u32, julian);
        value
    }

    #[test]
    fn microseconds_are_checked() {
        assert_eq!(to_microseconds(&raw(2_440_588, 1_000)).unwrap(), 1);
        assert!(to_microseconds(&raw(u32::MAX, 0)).is_err());
        assert!(to_microseconds(&raw(2_440_588, i64::MIN)).is_ok());
    }

    #[test]
    fn nanoseconds_saturate() {
        assert_eq!(to_nanoseconds(&raw(2_440_588, 5)), 5);
        assert_eq!(to_nanoseconds(&raw(2_440_587, i64::MIN)), -i64::MAX);
        assert_eq!(to_nanoseconds(&raw(u32::MAX, 0)), i64::MAX);
        assert_eq!(to_nanoseconds(&raw(0, 0)), -i64::MAX);
    }

    #[test]
    fn struct_parts_are_checked() {
        assert!(to_date(&raw(u32::MAX, 0)).is_err());
        assert_eq!(to_date(&raw(0, 0)).unwrap(), -2_440_588);
        assert!(to_time_ns(&raw(0, NANOSECONDS_PER_DAY + 1)).is_err());
        assert_eq!(to_time_ns(&raw(0, NANOSECONDS_PER_DAY)).unwrap(), NANOSECONDS_PER_DAY);
    }
}
