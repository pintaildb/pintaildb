//! Rows for one run of a generated kernel ([`crate::scan`]), as the engine describes them: where the values of each column
//! of each vector are. Both backends take it; what they hold of the memory its tiles point into is theirs (`Held`).

use std::sync::Arc;

#[cfg(target_os = "macos")]
use crate::metal_scan::Held;
use crate::scan::{Shape, Tile, VECTOR_ROWS};
#[cfg(not(target_os = "macos"))]
use crate::vulkan_scan::Held;

pub type Result<T> = std::result::Result<T, String>;

/// A place in memory that a batch's tiles point into: a storage block (`Scanner::block`) or values the
/// CPU decoded (`Scanner::values`).
#[derive(Debug, Clone, Copy)]
pub struct Place {
    /// its address on the GPU, as [`Tile::address`] has it
    pub(crate) address: u64,
    pub(crate) bytes: usize,
}

/// Rows for one run of the kernel: per vector its rows, then a tile for each column.
#[derive(Default)]
pub struct Batch {
    pub(crate) rows: Vec<u32>,
    pub(crate) tiles: Vec<Tile>,
    pub(crate) tables: Vec<u32>,
    /// what its tiles need of the kernel
    pub(crate) shape: Shape,
    /// the blocks its tiles point into, which nobody can write or free meanwhile
    pub(crate) blocks: Vec<Arc<Vec<u8>>>,
    /// what the backend has of them
    pub(crate) held: Held,
}

impl Batch {
    pub fn new(columns: usize) -> Self {
        Self {
            shape: Shape::new(columns),
            ..Self::default()
        }
    }

    pub(crate) fn columns(&self) -> usize {
        self.shape.wide.len()
    }

    /// How many vectors it has.
    pub fn vectors(&self) -> usize {
        self.rows.len()
    }

    /// Starts a vector of `rows` rows, whose tiles (one a column, in order) come next.
    pub fn vector(&mut self, rows: usize) -> Result<()> {
        if rows == 0 || rows > VECTOR_ROWS || self.tiles.len() != self.rows.len() * self.columns() {
            return Err(format!("a vector of {rows} rows after {} tiles", self.tiles.len()));
        }
        self.rows.push(rows as u32);
        Ok(())
    }

    /// The next column of the vector: `bits` bits a value, packed one after another from byte `byte` of `place` (none
    /// for no bits), to which `base` and `delta` times the row are added; if they are `running`, each is the difference to
    /// the value before and they are added up first; of a lookup, codes of the table at `table`.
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
        let columns = self.columns();
        let column = self.tiles.len() % columns;
        let rows = *self.rows.last().ok_or("a tile before any vector")? as usize;
        if self.tiles.len() >= self.rows.len() * columns || bits > 64 {
            return Err(format!(
                "a tile of {bits} bits after {} of {columns} columns",
                self.tiles.len()
            ));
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
            running: u32::from(running),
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
        let rows = *self.rows.last().ok_or("a tile before any vector")? as usize;
        let end = byte + (values as usize * bits as usize).div_ceil(8);
        if values == 0 || bits == 0 || end > place.bytes {
            return Err(format!("{values} values of runs to byte {end} of {}", place.bytes));
        }
        let end = runs_byte + rows.div_ceil(32) * 8;
        if end > runs.bytes || !runs_byte.is_multiple_of(8) {
            return Err(format!("runs to byte {end} of {}", runs.bytes));
        }
        let column = self.tiles.len() % self.columns();
        self.tile(None, 0, 0, 0, 0, false, values - 1)?;
        let tile = self.tiles.last_mut().ok_or("no tile")?;
        let address = place.address + byte as u64;
        (tile.address, tile.first) = (address & !3, (address & 3) as u32 * 8);
        tile.bits = bits;
        tile.runs = runs.address + runs_byte as u64;
        self.shape.add_tile(column, bits, 0, false);
        self.shape.runs[column] = true;
        Ok(())
    }

    /// Adds a lookup table, and returns where it starts. Codes past its end are the caller's to rule out.
    pub fn table(&mut self, values: &[u32]) -> u32 {
        let at = self.tables.len() as u32;
        self.tables.extend_from_slice(values);
        at
    }
}
