//! Rows for one run of a generated kernel ([`crate::scan`]), as the engine describes them: where the values of each column
//! of each vector are. Both backends take it; what they hold of the memory its tiles point into is theirs (`Held`).

use std::sync::Arc;

#[cfg(target_os = "macos")]
use crate::metal::Shared;
#[cfg(target_os = "macos")]
use crate::metal_scan::Held;
use crate::scan::{DOUBLE_ROWS, Form, MAX_EXPONENT, ScanQuery, Scramble, Shape, Tile, VECTOR_ROWS, largest_word};
#[cfg(not(target_os = "macos"))]
use crate::vulkan::Shared;
#[cfg(not(target_os = "macos"))]
use crate::vulkan_scan::Held;

/// What a scanner keeps between scans of the buffers that batches were in: enough for queries that decode little.
pub const KEPT_FREE_BYTES: usize = 64 << 20;

/// Lets go of the largest of `free` until no more than [`KEPT_FREE_BYTES`] are left.
pub(crate) fn keep_free(free: &mut Vec<Shared>) {
    free.sort_unstable_by_key(Shared::len);
    let mut kept = 0;
    let fit = free.iter().take_while(|buffer| {
        kept += buffer.len();
        kept <= KEPT_FREE_BYTES
    });
    let fit = fit.count();
    free.truncate(fit);
}

pub type Result<T> = std::result::Result<T, String>;

/// A place in memory that a batch's tiles point into: a storage block (`Scanner::block`) or values the
/// CPU decoded (`Scanner::values`).
#[derive(Debug, Clone, Copy)]
pub struct Place {
    /// its address on the GPU, as [`Tile::address`] has it
    pub(crate) address: u64,
    pub(crate) bytes: usize,
}

/// Rows for one run of the kernel: per vector its rows, then a tile for each column, and two for one of `DOUBLE`s.
#[derive(Default)]
pub struct Batch {
    pub(crate) rows: Vec<u32>,
    pub(crate) tiles: Vec<Tile>,
    pub(crate) tables: Vec<u32>,
    /// per tile of a vector, its column, and which of two it is where that has two
    slots: Vec<(usize, Option<usize>)>,
    /// what its tiles need of the kernel
    pub(crate) shape: Shape,
    /// the blocks its tiles point into, which nobody can write or free meanwhile
    pub(crate) blocks: Vec<Arc<Vec<u8>>>,
    /// what the backend has of them
    pub(crate) held: Held,
}

impl Batch {
    /// For a query of so many columns, none of `DOUBLE`s.
    pub fn new(columns: usize) -> Self {
        Self {
            slots: (0..columns).map(|c| (c, None)).collect(),
            shape: Shape::new(columns),
            ..Self::default()
        }
    }

    pub fn of(query: &ScanQuery) -> Self {
        let slots = |c| match query.is_double(c) {
            true => vec![(c, Some(0)), (c, Some(1))],
            false => vec![(c, None)],
        };
        Self {
            slots: (0..query.columns).flat_map(slots).collect(),
            ..Self::new(query.columns)
        }
    }

    /// Whether it has all the tiles of vectors of `query`.
    pub(crate) fn is_of(&self, query: &ScanQuery) -> bool {
        let doubles = self.slots.iter().filter(|(_, half)| *half == Some(0)).map(|(c, _)| *c);
        self.shape.wide.len() == query.columns
            && doubles.eq((0..query.columns).filter(|&c| query.is_double(c)))
            && self.tiles.len() == self.rows.len() * self.slots.len()
    }

    /// The column of the vector's next tile, which of its two tiles that is if it is of `DOUBLE`s, and the rows it has.
    fn next(&self) -> Result<(usize, Option<usize>, usize)> {
        let rows = *self.rows.last().ok_or("a tile before any vector")? as usize;
        let before = (self.rows.len() - 1) * self.slots.len();
        let slot = self.tiles.len().checked_sub(before).and_then(|at| self.slots.get(at));
        let &(column, half) = slot.ok_or_else(|| format!("a tile after {} of a vector", self.slots.len()))?;
        let rows = half.map_or(rows, |half| rows.saturating_sub(half * DOUBLE_ROWS).min(DOUBLE_ROWS));
        Ok((column, half, rows))
    }

    /// The memory of the copies it holds, of values the CPU decoded and, where the GPU cannot read them where they are,
    /// of blocks.
    pub fn copied_bytes(&self) -> usize {
        self.held.copied_bytes()
    }

    /// How many vectors it has.
    pub fn vectors(&self) -> usize {
        self.rows.len()
    }

    /// Starts a vector of `rows` rows, whose tiles (one a column, in order) come next.
    pub fn vector(&mut self, rows: usize) -> Result<()> {
        if rows == 0 || rows > VECTOR_ROWS || self.tiles.len() != self.rows.len() * self.slots.len() {
            return Err(format!("a vector of {rows} rows after {} tiles", self.tiles.len()));
        }
        self.rows.push(rows as u32);
        Ok(())
    }

    /// The next column of the vector: `bits` bits a value, packed one after another from byte `byte` of `place` (none
    /// for no bits), to which `base` and `delta` times the row are added; if they are `running`, each is the difference to
    /// the value before and they are added up first; of a lookup, codes of the table at `table`. Of `DOUBLE`s, [`Form::Keys`] of
    /// half of the vector.
    #[allow(clippy::too_many_arguments, reason = "the parts of a tile")]
    pub fn tile(
        &mut self,
        place: Option<Place>,
        byte: usize,
        bits: u32,
        base: i64,
        delta: i64,
        running: bool,
        table: u32,
    ) -> Result<()> {
        let (column, half, rows) = self.next()?;
        if bits > 64 || (half.is_some() && (delta != 0 || running)) {
            return Err(format!("a tile of {bits} bits"));
        }
        // the kernel reads whole words: from the one the first byte is in, to the one the last bit is in
        let (address, first) = match place {
            Some(place) if bits > 0 => {
                let address = place.address + byte as u64;
                let end = byte + (rows * bits as usize).div_ceil(8);
                if end > place.bytes {
                    return Err(format!("packed values to byte {end} of {}", place.bytes));
                }
                (address & !3, (address & 3) as u32 * 8)
            }
            _ if bits > 0 => return Err("packed values that are nowhere".into()),
            // set to somewhere the GPU can read when the batch goes
            _ => (0, 0),
        };
        self.shape.add_tile(column, bits, delta, running);
        self.tiles.push(Tile {
            address,
            base,
            delta,
            bits,
            first,
            table,
            form: u32::from(running),
            runs: 0,
        });
        Ok(())
    }

    /// The next column of the vector, as [`Self::tile`], where a row has the value of its run: `values` values of `bits`
    /// bits, packed from byte `byte` of `place` on, and from byte `runs_byte` of `runs` on, 8 bytes for every 32 rows: a
    /// bit for each that starts a run, then as 32 bits how many runs start before them, from the first value on. Rows
    /// that lead past the last value get that.
    pub fn runs(
        &mut self,
        (place, byte): (Place, usize),
        bits: u32,
        values: u32,
        (runs, runs_byte): (Place, usize),
    ) -> Result<()> {
        let (column, half, rows) = self.next()?;
        let end = byte + (values as usize * bits as usize).div_ceil(8);
        if values == 0 || bits == 0 || end > place.bytes {
            return Err(format!("{values} values of runs to byte {end} of {}", place.bytes));
        }
        let end = runs_byte + rows.div_ceil(32) * 8;
        if end > runs.bytes || !runs_byte.is_multiple_of(8) {
            return Err(format!("runs to byte {end} of {}", runs.bytes));
        }
        self.tile(None, 0, 0, 0, 0, false, values - 1)?;
        let tile = self.tiles.last_mut().ok_or("no tile")?;
        let address = place.address + byte as u64;
        (tile.address, tile.first) = (address & !3, (address & 3) as u32 * 8);
        tile.bits = bits;
        tile.runs = runs.address + runs_byte as u64;
        self.shape.add_tile(column, bits, 0, false);
        // a kernel looks for them in every tile of `DOUBLE`s
        self.shape.runs[column] |= half.is_none();
        Ok(())
    }

    /// The next tile of a column of `DOUBLE`s, as [`Self::tile`], stored in `form`. `exceptions` of [`Form::Decimals`] are the
    /// rows whose value is another than the packed one: from that byte of that place on, 8 bytes for every 32 of
    /// [`DOUBLE_ROWS`] rows, a bit for each such row, then as 32 bits how many come before them; then so many values, as
    /// [`crate::scan::double_key`] gives them.
    pub fn double(
        &mut self,
        (place, byte): (Option<Place>, usize),
        bits: u32,
        base: i64,
        form: Form,
        exceptions: Option<(Place, usize, usize)>,
    ) -> Result<()> {
        if self.next()?.1.is_none() {
            return Err("numbers in a column of integers".into());
        }
        let mut powers = 0;
        if let Form::Decimals { factor, exponent } = form {
            if factor.max(exponent) > MAX_EXPONENT {
                return Err(format!("10^{factor} and 10^-{exponent}"));
            }
            powers = u32::from(factor) | u32::from(exponent) << 8;
        } else if exceptions.is_some() {
            return Err("exceptions of no decimals".into());
        }
        let runs = match exceptions {
            None => 0,
            Some((place, byte, count)) => {
                let end = byte + DOUBLE_ROWS / 32 * 8 + count * 8;
                if end > place.bytes || !byte.is_multiple_of(8) {
                    return Err(format!("exceptions to byte {end} of {}", place.bytes));
                }
                place.address + byte as u64
            }
        };
        self.tile(place, byte, bits, base, 0, false, powers)?;
        let tile = self.tiles.last_mut().ok_or("no tile")?;
        (tile.form, tile.runs) = (form.number(), runs);
        Ok(())
    }

    /// Adds a lookup table, and returns where it starts. Codes past its end are the caller's to rule out.
    pub fn table(&mut self, values: &[u32]) -> u32 {
        let at = self.tables.len() as u32;
        self.tables.extend_from_slice(values);
        at
    }
}

/// A table of every group's rows, sums and largest values that all batches of a scan add into ([`Shape::shared`]): with a place
/// for every group, or a hash table ([`Shape::hashed`]). It can be read once the GPU is done with them all ([`Self::filled`]).
pub struct GroupTable {
    /// each batch the GPU has holds it too
    pub(crate) buffer: Arc<Shared>,
    layout: Layout,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Layout {
    /// of the whole table
    words: usize,
    /// of a place
    per_place: usize,
    sums: usize,
    /// which largest values have two words, a bit for each
    wide: u64,
    places: usize,
    /// of a hash table, how its numbers are mixed and the bits of `places`
    hashed: Option<(u32, u32)>,
}

impl GroupTable {
    /// Bytes of a table for batches of `shape`, whose hash table has `1 << places` places.
    pub fn bytes(query: &ScanQuery, shape: &Shape, places: u32) -> Option<usize> {
        Layout::of(query, shape, places).map(|layout| layout.words * 4)
    }

    /// Over `buffer`, all 0, of at least [`Self::bytes`].
    pub(crate) fn new(buffer: Shared, query: &ScanQuery, shape: &Shape, places: u32) -> Result<Self> {
        let layout = Layout::of(query, shape, places).ok_or("a table of no such size")?;
        if buffer.len() < layout.words * 4 {
            return Err(format!("{} bytes for {} words", buffer.len(), layout.words));
        }
        Ok(Self {
            buffer: Arc::new(buffer),
            layout,
        })
    }

    /// Whether the kernel of `query` for batches of `shape` stays within it: it writes as far as its shape's groups go, or
    /// as many places as it is told.
    pub(crate) fn is_of(&self, query: &ScanQuery, shape: &Shape) -> bool {
        Layout::of(query, shape, self.place_bits()) == Some(self.layout)
    }

    /// How many places it has: where it is no hash table, one for each group.
    pub fn places(&self) -> usize {
        self.layout.places
    }

    /// Of a hash table, the bits of [`Self::places`].
    pub(crate) fn place_bits(&self) -> u32 {
        self.layout.hashed.map_or(0, |(_, places)| places)
    }

    /// Moves what the batches added up to so far into `to`, all 0 and of more places, on up to `threads` threads. An error
    /// while the GPU has one of the batches still.
    pub fn move_to(self, to: &mut GroupTable, threads: usize) -> Result<()> {
        let from = self.filled()?;
        let (Some((bits, places)), Some((to_bits, to_places))) = (from.layout.hashed, to.layout.hashed) else {
            return Err("only a hash table grows".into());
        };
        let n = from.layout.per_place;
        if bits != to_bits || n != to.layout.per_place || to_places <= places {
            return Err("a table of another query".into());
        }
        let to = Arc::get_mut(&mut to.buffer).ok_or("the GPU has the table already")?;
        let to = &mut to.as_mut_slice::<u32>()[..n << to_places];
        let scramble = Scramble::new(bits);
        let from = from.words();
        // places after one another stay so: each thread has a part of both tables, and leaves the few groups that come to
        // lie past the end of its part
        let part = (from.len() / n).div_ceil(threads.clamp(1, 64));
        let larger = to_places - places;
        let mut left = Vec::new();
        std::thread::scope(|scope| {
            let parts = from.chunks(part * n).zip(to.chunks_mut((part * n) << larger));
            let parts = parts.enumerate().map(|(at, (from, to))| {
                let start = at * part;
                scope.spawn(move || move_part(scramble, (places, to_places), n, start, from, to))
            });
            let parts: Vec<_> = parts.collect();
            for part in parts {
                left.extend(part.join().map_err(|_| "a thread that moves groups failed")?);
            }
            Ok::<_, String>(())
        })?;
        for at in left {
            let group = &from[at * n..][..n];
            let (first, word) = scramble.place(scramble.at(at as u32, group[0], places), to_places);
            let place = |d: u32| (first.wrapping_add(d) & ((1 << to_places) - 1)) as usize * n;
            let d = (0..Scramble::PROBES).find(|&d| to[place(d)] == 0);
            let d = d.ok_or("a larger table without room")?;
            let place = &mut to[place(d)..][..n];
            place.copy_from_slice(group);
            place[0] = word | d;
        }
        Ok(())
    }

    /// What the batches added up to. An error while the GPU has one of them still.
    pub fn filled(self) -> Result<FilledTable> {
        let buffer = Arc::try_unwrap(self.buffer).map_err(|_| "the GPU still adds into the table")?;
        Ok(FilledTable {
            buffer,
            layout: self.layout,
        })
    }
}

/// Moves the groups of `from`, whose first place is `start` of `1 << places.0`, into `to`, the same part of a table of
/// `1 << places.1`. Gives the places of those that belong outside it.
fn move_part(
    scramble: Scramble,
    places: (u32, u32),
    n: usize,
    start: usize,
    from: &[u32],
    to: &mut [u32],
) -> Vec<usize> {
    let to_start = start << (places.1 - places.0);
    let mut left = Vec::new();
    for (at, group) in from.chunks_exact(n).enumerate() {
        if group[0] == 0 {
            continue;
        }
        let at = start + at;
        let (first, word) = scramble.place(scramble.at(at as u32, group[0], places.0), places.1);
        let own = (first as usize)
            .checked_sub(to_start)
            .and_then(|first| to.get_mut(first * n..));
        let places = own.unwrap_or_default().chunks_exact_mut(n).zip(0..Scramble::PROBES);
        let mut free = places.filter(|(place, _)| place[0] == 0);
        if let Some((place, d)) = free.next() {
            place.copy_from_slice(group);
            place[0] = word | d;
        } else {
            left.push(at);
        }
    }
    left
}

impl Layout {
    fn of(query: &ScanQuery, shape: &Shape, places: u32) -> Option<Self> {
        let sums = query.sums.len();
        let Some(bits) = shape.hashed else {
            let groups = shape.groups();
            return Some(Self {
                words: query.shared_table(groups).filter(|_| shape.shared)?,
                per_place: query.shared_words(),
                sums,
                wide: query.wide(),
                places: groups,
                hashed: None,
            });
        };
        let fits = Scramble::BITS.contains(&bits) && (Scramble::new(bits).min_places()..=bits).contains(&places);
        Some(Self {
            words: query.hashed_table(places).filter(|_| fits)?,
            per_place: query.hashed_words(),
            sums,
            wide: query.wide(),
            places: 1 << places,
            hashed: Some((bits, places)),
        })
    }
}

/// A [`GroupTable`] that the GPU is done with.
pub struct FilledTable {
    buffer: Shared,
    layout: Layout,
}

impl FilledTable {
    pub fn places(&self) -> usize {
        self.layout.places
    }

    fn words(&self) -> &[u32] {
        &self.buffer.as_slice::<u32>()[..self.layout.places * self.layout.per_place]
    }

    /// How many rows passed the filter but have a key outside its values, or another value that is. (Modulo 2^32, which
    /// no batch has.) Of a hash table, each batch says so itself.
    pub fn lost(&self) -> u32 {
        match self.layout.hashed {
            None => self.buffer.as_slice::<u32>()[self.layout.words - 1],
            Some(_) => 0,
        }
    }

    /// All of it, to read many groups.
    pub fn view(&self) -> FilledView<'_> {
        FilledView {
            words: self.words(),
            layout: self.layout,
            first: usize::from(self.layout.hashed.is_some()),
        }
    }
}

#[derive(Clone, Copy)]
pub struct FilledView<'a> {
    words: &'a [u32],
    layout: Layout,
    /// the first of a group's words in its place
    first: usize,
}

impl FilledView<'_> {
    /// How many rows the group at `place` has: 0 where there is none.
    pub fn rows(&self, place: usize) -> u32 {
        self.words[place * self.layout.per_place + self.first]
    }

    /// The number of the group at `place`, where there is one.
    pub fn number(&self, place: usize) -> u64 {
        match self.layout.hashed {
            None => place as u64,
            Some((bits, places)) => {
                let scramble = Scramble::new(bits);
                scramble.number(scramble.at(place as u32, self.words[place * self.layout.per_place], places))
            }
        }
    }

    pub fn sum(&self, place: usize, sum: usize) -> i64 {
        let at = place * self.layout.per_place + self.first + 1 + 2 * sum;
        (u64::from(self.words[at]) | u64::from(self.words[at + 1]) << 32) as i64
    }

    /// The largest value, or 0 where no row has one.
    pub fn largest(&self, place: usize, largest: usize) -> u64 {
        let Layout {
            per_place, sums, wide, ..
        } = self.layout;
        let at = place * per_place + self.first + 1 + 2 * sums + largest_word(wide, largest);
        let high = if wide >> largest & 1 == 1 {
            self.words[at + 1]
        } else {
            0
        };
        u64::from(self.words[at]) | u64::from(high) << 32
    }
}
