//! Rows of DOUBLEs that an aggregate keeps to read them many times, such as one that fits a model step by step. They stay
//! in memory while there is room, and go to a temporary file otherwise. Several threads read them at once.

use std::sync::atomic::{AtomicUsize, Ordering};

use pintaildb_common::types::LogicalType;
use pintaildb_common::vector::{DataChunk, Vector};
use pintaildb_common::{Error, ErrorKind, Result, STANDARD_VECTOR_SIZE};

use super::temporary::{Held, SharedFile, SpillFile, current};
use super::{interrupt, workers};
use pintaildb_common::memory_tag::MemoryTag;

/// The most values of a block, 1 MB: with many columns it has fewer rows.
const BLOCK_VALUES: usize = 1 << 17;
/// Of rows to come, room for this many at first.
const FIRST_ROWS: usize = 4;

/// The rows of a group, all of the same columns. Rows come in one by one, and can be read once all did
/// ([`Self::into_reader`]).
#[derive(Default)]
pub struct KeptRows {
    /// 0 before the first row
    columns: usize,
    rows: u64,
    /// the newest rows, fewer than a block, one after another
    newest: Vec<f64>,
    blocks: Vec<Block>,
    file: Option<SpillFile>,
    /// those of the rows that [`Self::append`] brought
    more_files: Vec<SpillFile>,
}

/// A block of rows, column by column.
enum Block {
    Memory {
        values: Vec<f64>,
        /// the room it takes, given back with it
        _held: Held,
    },
    File {
        /// which of the files: 0 for `file`, the others from 1
        file: usize,
        from: u64,
        to: u64,
    },
}

/// How many rows a full block of `columns` columns has.
fn block_rows(columns: usize) -> usize {
    (BLOCK_VALUES / columns).clamp(1, STANDARD_VECTOR_SIZE)
}

impl KeptRows {
    /// How many columns its rows have, 0 before the first.
    pub fn columns(&self) -> usize {
        self.columns
    }

    pub fn rows(&self) -> u64 {
        self.rows
    }

    /// The bytes on the heap that aren't counted already: those of the newest rows. (A full block takes its room from the
    /// query's memory itself.)
    pub fn uncounted_bytes(&self) -> usize {
        self.newest.capacity() * size_of::<f64>() + self.blocks.capacity() * size_of::<Block>()
    }

    /// Adds rows given by column: `columns` columns of `values.len() / columns` values each, as many as those before.
    pub fn add(&mut self, columns: usize, values: &[f64]) -> Result<()> {
        self.start(columns)?;
        let rows = values.len() / columns;
        for row in 0..rows {
            self.make_room(columns * FIRST_ROWS.min(rows - row));
            self.newest
                .extend((0..columns).map(|column| values[column * rows + row]));
            self.rows += 1;
            self.seal_if_full()?;
        }
        Ok(())
    }

    /// Adds the rows of `other`, which is left empty.
    pub fn append(&mut self, other: &mut Self) -> Result<()> {
        if other.columns == 0 {
            return Ok(());
        }
        self.start(other.columns)?;
        let other = std::mem::take(other);
        // the files keep their order: its first one comes after all of these
        let before = 1 + self.more_files.len();
        self.blocks.extend(other.blocks.into_iter().map(|block| match block {
            Block::File { file, from, to } => Block::File {
                file: before + file,
                from,
                to,
            },
            memory => memory,
        }));
        let (first, rest) = (other.file, other.more_files);
        if first.is_some() || !rest.is_empty() {
            // (a place for the first one even where there is none, as the others are counted from it)
            self.more_files.push(match first {
                Some(file) => file,
                None => current().spill_file(MemoryTag::HashTable)?,
            });
            self.more_files.extend(rest);
        }
        self.rows += other.rows - (other.newest.len() / other.columns) as u64;
        for row in other.newest.chunks_exact(other.columns) {
            self.make_room(row.len());
            self.newest.extend_from_slice(row);
            self.rows += 1;
            self.seal_if_full()?;
        }
        Ok(())
    }

    fn start(&mut self, columns: usize) -> Result<()> {
        if self.columns == 0 {
            self.columns = columns;
        }
        if columns == 0 || self.columns != columns {
            return Err(Error::new(ErrorKind::Internal, "kept rows of other columns"));
        }
        Ok(())
    }

    /// Room for `values` more in the newest rows, twice what there was, but not more than a block.
    fn make_room(&mut self, values: usize) {
        let need = self.newest.len() + values;
        if need > self.newest.capacity() {
            let block = block_rows(self.columns) * self.columns;
            let capacity = need.max(2 * self.newest.capacity()).min(block).max(need);
            self.newest.reserve_exact(capacity - self.newest.len());
        }
    }

    /// Makes the newest rows a block of their own once they fill one.
    fn seal_if_full(&mut self) -> Result<()> {
        let rows = block_rows(self.columns);
        if self.newest.len() < rows * self.columns {
            return Ok(());
        }
        let values = by_column(&self.newest, self.columns);
        self.newest.clear();
        let memory = current();
        let bytes = values.len() * size_of::<f64>();
        let mut held = memory.held(MemoryTag::HashTable);
        let can_spill = memory.can_spill();
        let fits = match can_spill {
            true => !memory.forces_spill() && held.try_grow_to_half(bytes),
            false => held.try_grow(bytes),
        };
        if fits {
            self.blocks.push(Block::Memory { values, _held: held });
            return Ok(());
        }
        // (without a directory for it, this is the error that says so)
        let file = match &mut self.file {
            Some(file) => file,
            none => none.insert(memory.spill_file(MemoryTag::HashTable)?),
        };
        let columns = values
            .chunks_exact(rows)
            .map(|column| Vector::from_fn(LogicalType::DOUBLE, rows, |row| column[row]))
            .collect();
        let from = file.position();
        file.write(&DataChunk::from_columns(columns, rows))?;
        let to = file.position();
        // a block takes a while to fill, and there may be many groups
        file.park()?;
        self.blocks.push(Block::File { file: 0, from, to });
        Ok(())
    }

    /// Ends the adding: the rows can be read from now on.
    pub fn into_reader(self) -> Result<KeptRowsReader> {
        // a place for `file` even where there is none
        let mut files = vec![self.file.map(SpillFile::into_shared).transpose()?];
        for file in self.more_files {
            files.push(Some(file.into_shared()?));
        }
        let newest = match self.newest.is_empty() {
            true => Vec::new(),
            false => by_column(&self.newest, self.columns),
        };
        Ok(KeptRowsReader {
            columns: self.columns,
            rows: self.rows,
            blocks: self.blocks,
            newest,
            files,
        })
    }
}

/// Runs `task` for each number below `count` on up to as many threads as the query has, and gives what they returned, in that
/// order, or the error of the first that failed: for work on rows that were read.
pub fn on_threads<T: Send>(count: usize, task: impl Fn(usize) -> Result<T> + Sync) -> Result<Vec<T>> {
    workers::parts(current().threads(), count, task)
}

/// Rows one after another as columns one after another.
fn by_column(rows: &[f64], columns: usize) -> Vec<f64> {
    let count = rows.len() / columns;
    let mut values = Vec::with_capacity(rows.len());
    for column in 0..columns {
        values.extend((0..count).map(|row| rows[row * columns + column]));
    }
    values
}

/// Rows of [`KeptRows`] that can be read as often as wanted.
pub struct KeptRowsReader {
    columns: usize,
    rows: u64,
    blocks: Vec<Block>,
    /// the last block, not full; may be empty
    newest: Vec<f64>,
    files: Vec<Option<SharedFile>>,
}

/// Rows of a [`KeptRowsReader`], column by column.
#[derive(Clone, Copy)]
pub struct RowsBlock<'a> {
    pub rows: usize,
    pub values: &'a [f64],
}

impl<'a> RowsBlock<'a> {
    pub fn column(&self, column: usize) -> &'a [f64] {
        &self.values[column * self.rows..][..self.rows]
    }
}

impl KeptRowsReader {
    pub fn columns(&self) -> usize {
        self.columns
    }

    pub fn rows(&self) -> u64 {
        self.rows
    }

    /// Reads all rows once, on up to as many threads as the query has. Each thread has a value of `start` that `read` gets
    /// with each of its blocks; gives those of all threads. Which rows are in a block, and which thread gets it, differs from
    /// run to run.
    pub fn read<T: Send>(
        &self,
        start: impl Fn() -> T + Sync,
        read: impl Fn(&mut T, RowsBlock<'_>) -> Result<()> + Sync,
    ) -> Result<Vec<T>> {
        let blocks = self.blocks.len() + usize::from(!self.newest.is_empty());
        let threads = current().threads().clamp(1, blocks.max(1));
        let next = AtomicUsize::new(0);
        workers::parts(threads, threads, |_| {
            let mut own = start();
            let mut values = Vec::new();
            loop {
                interrupt::check()?;
                let at = next.fetch_add(1, Ordering::Relaxed);
                let values = match self.blocks.get(at) {
                    Some(Block::Memory { values, .. }) => values,
                    Some(Block::File { file, from, to }) => {
                        self.read_file(*file, *from, *to, &mut values)?;
                        &values
                    }
                    None if at == self.blocks.len() && !self.newest.is_empty() => &self.newest,
                    None => return Ok(own),
                };
                let rows = values.len() / self.columns;
                read(&mut own, RowsBlock { rows, values })?;
            }
        })
    }

    fn read_file(&self, file: usize, from: u64, to: u64, values: &mut Vec<f64>) -> Result<()> {
        let file = self.files.get(file).and_then(Option::as_ref);
        let file = file.ok_or_else(|| Error::new(ErrorKind::Internal, "a block of kept rows without its file"))?;
        let chunk = file.read_at(from, to)?;
        values.clear();
        for column in 0..chunk.column_count() {
            let column = chunk.column(column).to_unified(chunk.len());
            let data = column.data::<f64>();
            values.extend((0..chunk.len()).map(|row| data[column.sel.get(row)]));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::super::temporary::{QueryMemory, with_memory};
    use super::*;
    use crate::storage::buffer_pool::BufferPool;

    /// Adds rows `(i, -i, 0.5 * i, ...)` to several states, which come together, and reads them twice.
    fn check(limit: usize, directory: bool, columns: usize, states: usize, rows: usize) -> Result<u64> {
        let folder = std::env::temp_dir().join(format!("pintail-kept-rows-{}", std::process::id()));
        let pool = BufferPool::new(limit);
        let memory = QueryMemory::new(pool.clone(), directory.then_some(folder), None);
        memory.set_threads(4);
        let spilled = with_memory(memory.clone(), || {
            let mut all = KeptRows::default();
            for state in 0..states {
                let mut kept = KeptRows::default();
                let mine: Vec<f64> = (0..rows).filter(|i| i % states == state).map(|i| i as f64).collect();
                for part in mine.chunks(700) {
                    let values: Vec<f64> = (0..columns)
                        .flat_map(|c| part.iter().map(move |i| if c == 1 { -i } else { i / (c + 1) as f64 }))
                        .collect();
                    kept.add(columns, &values)?;
                }
                all.append(&mut kept)?;
                assert_eq!(kept.rows(), 0);
            }
            assert_eq!(all.rows(), rows as u64);
            let reader = all.into_reader()?;
            let mut spilled = 0;
            for _ in 0..2 {
                let read = reader.read(
                    || vec![0u64; rows],
                    |seen, block| {
                        for (row, first) in block.column(0).iter().enumerate() {
                            seen[*first as usize] += 1;
                            for column in 1..columns {
                                let expected = if column == 1 {
                                    -first
                                } else {
                                    first / (column + 1) as f64
                                };
                                assert_eq!(block.column(column)[row], expected);
                            }
                        }
                        Ok(())
                    },
                )?;
                for row in 0..rows {
                    assert_eq!(read.iter().map(|seen| seen[row]).sum::<u64>(), 1, "row {row}");
                }
                spilled = reader.blocks.iter().filter(|b| matches!(b, Block::File { .. })).count() as u64;
            }
            Ok(spilled)
        });
        assert_eq!(pool.used_memory(), 0, "what the blocks took came back");
        spilled
    }

    #[test]
    fn rows_come_back_each_time() {
        for (columns, states, rows) in [
            (1, 1, 0),
            (1, 1, 1),
            (2, 3, 2047),
            (3, 1, 2048),
            (3, 4, 40_000),
            (900, 2, 700),
        ] {
            assert_eq!(check(1 << 30, true, columns, states, rows).unwrap(), 0);
        }
    }

    #[test]
    fn rows_without_room_go_to_files() {
        // 40,000 rows of 6 columns are 2 MB, of which half a MB stays
        for states in [1, 3] {
            let spilled = check(1 << 20, true, 6, states, 40_000).unwrap();
            assert!(spilled > 5, "{spilled} blocks in files");
        }
        // an error while they are read leaves no file behind
        let folder = std::env::temp_dir().join(format!("pintail-kept-rows-error-{}", std::process::id()));
        let pool = BufferPool::new(1 << 20);
        with_memory(QueryMemory::new(pool.clone(), Some(folder.clone()), None), || {
            let mut kept = KeptRows::default();
            kept.add(1, &vec![1.0; 200_000]).unwrap();
            let files = || std::fs::read_dir(&folder).map_or(0, |files| files.count());
            assert_eq!(files(), 1);
            let reader = kept.into_reader().unwrap();
            let failed = reader.read(|| (), |_, _| Err(Error::new(ErrorKind::InvalidInput, "stop")));
            assert_eq!(failed.unwrap_err().kind, ErrorKind::InvalidInput);
            drop(reader);
            assert_eq!(files(), 0);
        });
        assert_eq!(pool.used_memory(), 0);
        // and with nowhere to go they are an error
        assert_eq!(
            check(1 << 20, false, 6, 1, 40_000).unwrap_err().kind,
            ErrorKind::OutOfMemory
        );
    }

    #[test]
    fn encrypted_files_hold_no_values() {
        let value = 1_234.567_891_f64;
        for encrypted in [false, true] {
            let folder = std::env::temp_dir().join(format!("pintail-kept-rows-{encrypted}-{}", std::process::id()));
            let memory = QueryMemory::new(BufferPool::new(1 << 20), Some(folder.clone()), None);
            memory.set_encrypt_files(encrypted);
            with_memory(memory, || {
                let mut kept = KeptRows::default();
                let values: Vec<f64> = (0..200_000).map(|i| value + f64::from(i % 3)).collect();
                kept.add(1, &values).unwrap();
                let reader = kept.into_reader().unwrap();
                let mut plain = false;
                for file in std::fs::read_dir(&folder).unwrap() {
                    let bytes = std::fs::read(file.unwrap().path()).unwrap();
                    assert!(bytes.len() > 100_000);
                    plain |= bytes.windows(8).any(|part| part == value.to_le_bytes());
                }
                assert_eq!(plain, !encrypted);
                let sums = reader.read(
                    || 0,
                    |found, block| {
                        *found += block.column(0).iter().filter(|got| **got == value).count();
                        Ok(())
                    },
                );
                assert_eq!(sums.unwrap().iter().sum::<usize>(), 66_667);
            });
            let _ = std::fs::remove_dir_all(folder);
        }
    }
}
