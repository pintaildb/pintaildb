//! The rows an aggregate with ORDER BY has yet to see: kept as they come, then put in order group by group.

use super::workers;
use crate::function::aggregates::{AggregateFunction, StateList};
use pintaildb_common::column_data::ColumnDataCollection;
use pintaildb_common::types::{LogicalType, StringT};
use pintaildb_common::vector::{ChunkRows, DataChunk, SelectionVector, Vector};
use pintaildb_common::{Result, STANDARD_VECTOR_SIZE};
use std::cmp::Ordering;
use std::ops::Range;

/// About how many rows a thread puts in order at once.
const PIECE_ROWS: usize = 1 << 16;

/// Rows an aggregate with ORDER BY has yet to see, as they came.
#[derive(Debug, Default)]
pub struct HeldRows {
    /// the sort key of each row (BLOB), the aggregate's input (none for `count(*)`), and its group (BIGINT) if `grouped`
    rows: Option<ColumnDataCollection>,
    /// whether there is more than the one group of an aggregate without GROUP BY
    grouped: bool,
}

/// A row among those of its group.
#[derive(Debug, Clone, Copy, Default)]
struct PlacedRow {
    /// the first bytes of its key past those that all keys share: most keys differ in them, and a comparison need not
    /// look the keys up
    start: u64,
    /// [`ChunkRows::id`]
    id: u32,
}

/// The groups whose rows a thread takes at once.
struct Piece<'a> {
    groups: Range<usize>,
    rows: &'a mut [PlacedRow],
}

/// What the sort keys of some rows have in common.
struct KeyShape {
    /// how many bytes all of them start with
    shared: usize,
    /// whether the 8 bytes after those are all there is
    short: bool,
}

impl KeyShape {
    /// Of the keys in the first column of `rows`.
    fn of(rows: &ChunkRows) -> Self {
        let first = rows.chunks().iter().find(|chunk| !chunk.is_empty());
        let first = first.and_then(|chunk| chunk.column(0).str_at(0)).unwrap_or_default();
        let (mut shared, mut same_length) = (first.len(), true);
        for chunk in rows.chunks() {
            chunk.column(0).each_str(chunk.len(), |_, key| {
                let key = key.unwrap_or_default();
                same_length &= key.len() == first.len();
                if !key.starts_with(&first[..shared]) {
                    shared = first.iter().zip(key).take_while(|(a, b)| a == b).count();
                }
            });
        }
        Self {
            shared,
            short: same_length && first.len() - shared <= 8,
        }
    }

    fn start(&self, key: &[u8]) -> u64 {
        let key = &key[self.shared..];
        if let Some(start) = key.first_chunk() {
            return u64::from_be_bytes(*start);
        }
        let mut start = [0; 8];
        start[..key.len()].copy_from_slice(key);
        u64::from_be_bytes(start)
    }
}

impl HeldRows {
    pub fn new(grouped: bool) -> Self {
        Self { rows: None, grouped }
    }

    pub fn is_grouped(&self) -> bool {
        self.grouped
    }

    /// Adds a row for each of `rows`, (row of the chunk, group), whose key is `key` of the row of the chunk.
    pub fn append<'a>(&mut self, rows: &[(usize, usize)], key: impl Fn(usize) -> &'a [u8], input: Option<&Vector>) {
        if rows.is_empty() {
            return;
        }
        let mut keys = Vector::new(LogicalType::BLOB, rows.len());
        keys.set_strs(rows.iter().map(|&(row, _)| key(row)));
        let mut columns = vec![keys];
        if let Some(input) = input {
            let mut input = input.clone();
            // all rows of the chunk, or its first: as they are, which need not be copied
            if rows.iter().enumerate().any(|(at, &(row, _))| at != row) {
                let taken = rows.iter().map(|&(row, _)| row as u32).collect();
                input.slice(&SelectionVector::from_vec(taken), rows.len());
            }
            columns.push(input);
        }
        if self.grouped {
            columns.push(Vector::from_fn::<i64>(LogicalType::BIGINT, rows.len(), |at| {
                rows[at].1 as i64
            }));
        }
        let chunk = DataChunk::from_columns(columns, rows.len());
        self.rows
            .get_or_insert_with(|| ColumnDataCollection::new(chunk.types()))
            .append_dense(&chunk);
    }

    pub fn len(&self) -> usize {
        self.rows.as_ref().map_or(0, ColumnDataCollection::len)
    }

    /// What the keys take, besides those too long for a [`StringT`].
    pub fn key_bytes(&self) -> usize {
        self.len() * std::mem::size_of::<StringT>()
    }

    /// The rows of the groups that went to each of `parts` parts, in the order they came: `places` has the part of each
    /// group, and its number there.
    pub fn split(self, places: &[(usize, usize)], parts: usize) -> Vec<Self> {
        let grouped = self.grouped;
        let mut split: Vec<Self> = (0..parts).map(|_| Self::new(grouped)).collect();
        let chunks: Vec<DataChunk> = self.rows.map_or(Vec::new(), |rows| rows.chunks().cloned().collect());
        // (each chunk is gone once its rows are in their parts)
        for chunk in chunks {
            let last = chunk.column_count() - 1;
            let mut rows: Vec<Vec<(usize, usize)>> = vec![Vec::new(); parts];
            for (row, &group) in chunk.column(last).data::<i64>()[..chunk.len()].iter().enumerate() {
                let (part, id) = places[group as usize];
                rows[part].push((row, id));
            }
            let keys = chunk.column(0).to_unified(chunk.len());
            let input = (last > 1).then(|| chunk.column(1));
            for (part, rows) in split.iter_mut().zip(&rows) {
                part.append(rows, |row| keys.str_at(row), input);
            }
        }
        split
    }

    /// The rows by the numbers [`ChunkRows::id`] gives them.
    pub fn into_rows(self) -> Option<ChunkRows> {
        let rows = self.rows?;
        let types = rows.types().to_vec();
        Some(ChunkRows::new(rows.chunks().cloned().collect(), &types, false))
    }

    /// The numbers of `rows` in the order they came.
    pub fn ids(rows: &ChunkRows) -> impl Iterator<Item = u32> + '_ {
        let chunks = rows.chunks().iter().enumerate();
        chunks.flat_map(|(chunk, rows)| (0..rows.len()).map(move |row| ChunkRows::id(chunk, row)))
    }

    /// Gives `function` the rows of each group in the order of their keys, those of equal keys as they came, on up to
    /// `threads` threads: `states` has the state of each group. Calls `taken` with each chunk of its input that went
    /// in, and by how many bytes the states grew that say what they take.
    pub fn update(
        self,
        function: &AggregateFunction,
        states: &mut StateList,
        threads: usize,
        taken: impl Fn(Option<&Vector>, usize, isize) -> Result<()> + Sync,
    ) -> Result<()> {
        let (grouped, groups) = (self.grouped, states.len());
        let Some(rows) = self.into_rows() else {
            return Ok(());
        };
        let shape = KeyShape::of(&rows);
        let (mut order, ends) = place(&rows, &shape, grouped, groups)?;
        let threads = if function.user.is_some() { 1 } else { threads };
        {
            let (rows, shape, ends) = (&rows, &shape, &ends);
            let tasks = pieces(&mut order, ends)
                .into_iter()
                .map(|piece| || sort_piece(rows, shape, ends, piece))
                .collect();
            run(tasks, threads)?;
        }
        // once in order, they need no keys
        let values: Vec<DataChunk> = rows
            .chunks()
            .iter()
            .map(|chunk| DataChunk::from_columns(chunk.columns()[1..].to_vec(), chunk.len()))
            .collect();
        drop(rows);
        let types = values.first().map_or_else(Vec::new, DataChunk::types);
        let values = (!types.is_empty()).then(|| ChunkRows::new(values, &types, false));
        let update = |piece: &Piece, states: &mut StateList| -> Result<()> {
            for part in piece.rows.chunks(STANDARD_VECTOR_SIZE) {
                super::interrupt::check()?;
                let Some(values) = &values else {
                    // `count(*)` of the one group
                    let rows: Vec<(usize, usize)> = (0..part.len()).map(|row| (row, 0)).collect();
                    let grown = function.update_list_counted(None, part.len(), &rows, states)?;
                    taken(None, part.len(), grown)?;
                    continue;
                };
                let ids: Vec<u32> = part.iter().map(|row| row.id).collect();
                for chunk in values.gather(&ids) {
                    let count = chunk.len();
                    let mut columns = chunk.into_columns();
                    let rows: Vec<(usize, usize)> = match grouped.then(|| columns.pop()).flatten() {
                        Some(groups) => groups.data::<i64>()[..count]
                            .iter()
                            .enumerate()
                            .map(|(row, &group)| (row, group as usize - piece.groups.start))
                            .collect(),
                        None => (0..count).map(|row| (row, 0)).collect(),
                    };
                    let input = columns.pop();
                    let grown = function.update_list_counted(input.as_ref(), count, &rows, states)?;
                    taken(input.as_ref(), count, grown)?;
                }
            }
            Ok(())
        };
        let pieces = pieces(&mut order, &ends);
        if threads < 2 || pieces.len() < 2 {
            let all = Piece {
                groups: 0..groups,
                rows: &mut order,
            };
            return update(&all, states);
        }
        // each thread has the states of its groups, which go back together afterwards
        let mut of_pieces: Vec<StateList> = pieces[1..]
            .iter()
            .rev()
            .map(|piece| states.split_off(piece.groups.start))
            .collect();
        of_pieces.push(std::mem::replace(states, StateList::new(function.kind)));
        let tasks = pieces
            .into_iter()
            .zip(of_pieces.into_iter().rev())
            .map(|(piece, mut states)| {
                let update = &update;
                move || update(&piece, &mut states).map(|()| states)
            })
            .collect();
        let mut done = run(tasks, threads)?.into_iter();
        *states = done.next().expect("there are several pieces");
        done.for_each(|piece| states.append(piece));
        Ok(())
    }
}

/// [`workers::each`], but one after another here for a single thread.
fn run<T: Send, F: FnOnce() -> Result<T> + Send>(tasks: Vec<F>, threads: usize) -> Result<Vec<T>> {
    if threads < 2 {
        return tasks.into_iter().map(|task| task()).collect();
    }
    workers::each(tasks)
}

/// The rows of `rows` by group, those of a group as they came, and where the rows of each of the `groups` groups end.
fn place(rows: &ChunkRows, shape: &KeyShape, grouped: bool, groups: usize) -> Result<(Vec<PlacedRow>, Vec<usize>)> {
    // where the next row of each group goes: at first, where its first does
    let mut next = vec![0usize; groups + 1];
    for chunk in rows.chunks() {
        match groups_of(chunk).filter(|_| grouped) {
            Some(groups) => groups.iter().for_each(|&group| next[group as usize + 1] += 1),
            None => next[1] += chunk.len(),
        }
    }
    for group in 0..groups {
        next[group + 1] += next[group];
    }
    let mut order = vec![PlacedRow::default(); next[groups]];
    for (number, chunk) in rows.chunks().iter().enumerate() {
        super::interrupt::check()?;
        let groups = groups_of(chunk).filter(|_| grouped);
        chunk.column(0).each_str(chunk.len(), |row, key| {
            let to = &mut next[groups.map_or(0, |groups| groups[row] as usize)];
            order[*to] = PlacedRow {
                start: shape.start(key.unwrap_or_default()),
                id: ChunkRows::id(number, row),
            };
            *to += 1;
        });
    }
    // each is now where its rows end
    next.truncate(groups);
    Ok((order, next))
}

/// The groups of the rows of `chunk`, its last column, if it has them.
fn groups_of(chunk: &DataChunk) -> Option<&[i64]> {
    let groups = chunk.columns().last()?;
    (groups.logical_type() == &LogicalType::BIGINT).then(|| &groups.data::<i64>()[..chunk.len()])
}

/// `order` in parts of whole groups, of about [`PIECE_ROWS`] rows each: together they have all groups.
fn pieces<'a>(mut order: &'a mut [PlacedRow], ends: &[usize]) -> Vec<Piece<'a>> {
    let mut pieces = Vec::new();
    let (mut first, mut before) = (0, 0);
    for (group, &end) in ends.iter().enumerate() {
        if end - before >= PIECE_ROWS || group + 1 == ends.len() {
            let (rows, rest) = order.split_at_mut(end - before);
            pieces.push(Piece {
                groups: first..group + 1,
                rows,
            });
            order = rest;
            (first, before) = (group + 1, end);
        }
    }
    pieces
}

/// Puts the rows of each group of `piece` in the order of their keys, the first column of `rows`.
fn sort_piece(rows: &ChunkRows, shape: &KeyShape, ends: &[usize], piece: Piece) -> Result<()> {
    super::interrupt::check()?;
    let key = |id: u32| {
        let (chunk, row) = ChunkRows::position(id);
        rows.chunks()[chunk].column(0).str_at(row).unwrap_or_default()
    };
    let compare = |a: &PlacedRow, b: &PlacedRow| {
        let longer = || {
            if shape.short {
                Ordering::Equal
            } else {
                key(a.id).cmp(key(b.id))
            }
        };
        a.start.cmp(&b.start).then_with(longer).then(a.id.cmp(&b.id))
    };
    let start = piece.groups.start.checked_sub(1).map_or(0, |group| ends[group]);
    let mut from = 0;
    for group in piece.groups {
        let to = ends[group] - start;
        piece.rows[from..to].sort_unstable_by(compare);
        from = to;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn held(keys: &[(&[u8], usize)], grouped: bool) -> HeldRows {
        let mut held = HeldRows::new(grouped);
        for (first, keys) in keys.chunks(STANDARD_VECTOR_SIZE).enumerate() {
            let rows: Vec<(usize, usize)> = keys.iter().enumerate().map(|(row, &(_, group))| (row, group)).collect();
            let values = Vector::from_fn::<i64>(LogicalType::BIGINT, keys.len(), |row| {
                (first * STANDARD_VECTOR_SIZE + row) as i64
            });
            held.append(&rows, |row| keys[row].0, Some(&values));
        }
        held
    }

    fn orders(held: HeldRows, groups: usize) -> Vec<Vec<u32>> {
        let grouped = held.is_grouped();
        let rows = held.into_rows().unwrap();
        let shape = KeyShape::of(&rows);
        let (mut order, ends) = place(&rows, &shape, grouped, groups).unwrap();
        for piece in pieces(&mut order, &ends) {
            sort_piece(&rows, &shape, &ends, piece).unwrap();
        }
        let mut from = 0;
        ends.iter()
            .map(|&end| {
                let group = &order[std::mem::replace(&mut from, end)..end];
                group.iter().map(|row| row.id).collect()
            })
            .collect()
    }

    #[test]
    fn groups_are_sorted_by_key_then_as_they_came() {
        let keys: [(&[u8], usize); 7] = [
            (b"b", 2),
            (b"a", 0),
            (b"a", 2),
            (b"shared, and more", 2),
            (b"shared, and less", 2),
            (b"a", 2),
            (b"", 0),
        ];
        assert_eq!(
            orders(held(&keys, true), 4),
            [vec![6, 1], vec![], vec![2, 5, 0, 4, 3], vec![]]
        );
        let keys: [(&[u8], usize); 4] = [
            (b"shared, b", 0),
            (b"shared, a", 0),
            (b"shared, b", 0),
            (b"shared, ", 0),
        ];
        assert_eq!(orders(held(&keys, false), 1), [[3, 1, 0, 2]]);
    }

    #[test]
    fn pieces_have_all_groups() {
        let mut order = vec![PlacedRow::default(); 5 * PIECE_ROWS / 2];
        let ends = [
            0,
            10,
            PIECE_ROWS + 1,
            PIECE_ROWS + 1,
            5 * PIECE_ROWS / 2,
            5 * PIECE_ROWS / 2,
        ];
        let pieces = pieces(&mut order, &ends);
        let groups: Vec<_> = pieces
            .iter()
            .map(|piece| (piece.groups.clone(), piece.rows.len()))
            .collect();
        assert_eq!(
            groups,
            [(0..3, PIECE_ROWS + 1), (3..5, 3 * PIECE_ROWS / 2 - 1), (5..6, 0)]
        );
    }

    #[test]
    fn keys_start_after_what_they_share() {
        let shape_of = |keys: &[&[u8]]| {
            let keys: Vec<(&[u8], usize)> = keys.iter().map(|&key| (key, 0)).collect();
            KeyShape::of(&held(&keys, false).into_rows().unwrap())
        };
        let shape = shape_of(&[b"\x01abcde", b"\x01abxyz", b"\x01abc"]);
        assert_eq!((shape.shared, shape.short), (3, false));
        assert_eq!(shape.start(b"\x01abcde"), u64::from_be_bytes(*b"cde\0\0\0\0\0"));
        let shape = shape_of(&[&[1, 0, 0, 0, 0, 0, 0, 0, 7], &[1, 9, 0, 0, 0, 0, 0, 0, 1]]);
        assert_eq!((shape.shared, shape.short), (1, true));
    }
}
