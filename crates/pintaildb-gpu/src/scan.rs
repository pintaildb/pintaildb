//! A scan, filter and grouped sums whose kernel is generated for the query (`docs/GPU_DESIGN.md`, step G3).
//!
//! A [`ScanQuery`] is the query's shape: its columns, filter, group keys and sums. [`source`] writes the Metal kernel
//! for it. The rows come in batches of *vectors* of up to 2048 rows, and each column of a vector is a [`Tile`]: where
//! its bit-packed values are in a storage block and what to add to them. Every encoding the GPU reads is the same
//! formula, `base + row * delta + packed[row]`, with no bits for constants and no delta for most, so the kernel has no
//! branch on it. Values stored as differences to the value before are the same formula with the sum of the packed values
//! up to the row's instead of the row's own ([`Running`]). Of values stored once for a run of rows, a row takes the packed
//! value of its run, which a bitmap of where runs start tells ([`Tile::runs`]). Strings of a small dictionary are their packed codes looked up in a table.
//!
//! Besides sums there are largest values ([`Largest`]). An M1 has no atomic maximum of 64 bits: where several threads keep one
//! value that is wide, the rows are read twice, first for the largest high words, then for the largest low words of the values
//! that have those.
//!
//! Three ways to add a row to its group. With few sums in all, every thread keeps those of all groups and adds the row to
//! each group under a mask. With more, they no longer fit its registers, and the kernel gets many times slower at once
//! (§12.5); then a threadgroup keeps one table of sums that its threads add into atomically. Where that does not fit the
//! threadgroup's memory either, all threads of all batches add into one table in the memory the CPU shares
//! ([`Shape::shared`], §12.12).

use std::fmt::Write;

use crate::query::{Op, Program};

/// The most rows of a vector.
pub const VECTOR_ROWS: usize = 2048;
/// Threads of a threadgroup, and lanes of a SIMD group (the device is asked for both).
pub const THREADS: usize = 256;
pub const LANES: usize = 32;
/// Sums, of all groups together, up to which each thread keeps its own and adds a row to every group under a mask. With
/// 6 a group, on an M1 Pro, masking was 1.4 times as fast as the table at 1 group and 1.1 at 2, level at 3, 1.6 times as
/// slow at 4 and 6 times as slow at 6.
pub const MAX_MASKED_SLOTS: usize = 16;
/// Sums a threadgroup keeps (64-bit, in its 32 KiB of memory).
pub const MAX_SLOTS: usize = 2048;

/// A query's shape: what its kernel is generated from, besides the widths and group counts of a batch.
#[derive(Debug, Clone, Default)]
pub struct ScanQuery {
    /// how many columns it reads
    pub columns: usize,
    /// per column, whether its packed values are looked up in a table (dictionary codes)
    pub lookup: Vec<bool>,
    /// per column, whether its values are `DOUBLE`s, which programs see as [`double_key`] gives them (none are where this is
    /// shorter)
    pub doubles: Vec<bool>,
    /// what [`Op::In`] looks for a value in: each sorted, without duplicates, and not empty
    pub lists: Vec<Vec<i64>>,
    pub filter: Option<Program>,
    /// each key's place among its values, from 0
    pub keys: Vec<Program>,
    /// what is added up per group, besides its rows
    pub sums: Vec<Program>,
    /// what is kept the largest of per group
    pub largest: Vec<Largest>,
}

/// The most values the lists of a query have together.
pub const MAX_LISTED: usize = 1 << 14;

/// The largest value of a group's rows, of those that have one; 0 where none has. A row with a value that `size` has no
/// room for is put in no group, as one whose key is outside its values.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Largest {
    pub value: Program,
    /// whether the row has a value (not 0), if not all have
    pub valid: Option<Program>,
    pub size: Size,
}

/// What the values of a [`Largest`] are between.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Size {
    /// 1 to 2^32 - 1
    Narrow,
    /// 1 to 2^62 - 1
    Wide,
    /// 2^32 to 2^64 - 1, without a sign
    Full,
}

impl Size {
    /// Whether the values take two words.
    pub fn is_wide(self) -> bool {
        self != Size::Narrow
    }

    /// The largest value.
    pub fn most(self) -> u64 {
        match self {
            Size::Narrow => u32::MAX.into(),
            Size::Wide => (1 << 62) - 1,
            Size::Full => u64::MAX,
        }
    }
}

/// Rows of a [`Tile`] of `DOUBLE`s: each vector has two, as the storage compresses so many together.
pub const DOUBLE_ROWS: usize = 1024;

/// The key of every NaN, which are all equal and larger than any other number.
const NAN_KEY: i64 = 0x7FF8 << 48;

/// A `DOUBLE` as an integer, which compare as the numbers do: its bits, without the sign, negated where it has one. So both
/// zeros are 0. `i64::MIN` is no number's.
pub fn double_key(value: f64) -> i64 {
    if value.is_nan() {
        return NAN_KEY;
    }
    let bits = value.to_bits() as i64;
    if bits < 0 { -(bits & i64::MAX) } else { bits }
}

/// The number that [`double_key`] made `key` of; of the zeros, the one without a sign.
pub fn double_of_key(key: i64) -> f64 {
    let magnitude = f64::from_bits(key.unsigned_abs());
    if key < 0 { -magnitude } else { magnitude }
}

/// How a tile's packed values are `DOUBLE`s. The numbers are those of [`Tile::form`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Form {
    /// as [`double_key`] gives them
    Keys,
    /// as integers, of which each is 10^`factor` times, then 10^-`exponent` times as large, rounded after each step (ALP);
    /// both at most [`MAX_EXPONENT`]
    Decimals { factor: u8, exponent: u8 },
    /// as they are in memory
    Bits,
}

impl Form {
    pub(crate) fn number(self) -> u32 {
        match self {
            Form::Keys => 0,
            Form::Decimals { .. } => 1,
            Form::Bits => 2,
        }
    }
}

pub const MAX_EXPONENT: u8 = 18;

/// 10^-0 to 10^-18.
const TENTHS: [f64; MAX_EXPONENT as usize + 1] = [
    1e0, 1e-1, 1e-2, 1e-3, 1e-4, 1e-5, 1e-6, 1e-7, 1e-8, 1e-9, 1e-10, 1e-11, 1e-12, 1e-13, 1e-14, 1e-15, 1e-16, 1e-17,
    1e-18,
];

/// The number that [`Form::Decimals`] has as `encoded`, as the kernels compute it.
pub fn decimal(encoded: i64, factor: u8, exponent: u8) -> f64 {
    encoded as f64 * 10u64.pow(factor.into()) as f64 * TENTHS[usize::from(exponent)]
}

/// Arrays of a kernel, each with an element for every exponent of ten up to [`MAX_EXPONENT`]: the bits of 10^e and of 10^-e as
/// `DOUBLE`s, 10^e as an integer, and up to which integer the product with that is of 64 bits and the integer itself is a
/// `DOUBLE`, so that rounding only the product gives the same.
pub(crate) fn powers_of_ten(suffix: &str) -> [(&'static str, String); 4] {
    let list = |value: &dyn Fn(u8) -> u64| {
        let all = (0..=MAX_EXPONENT).map(|e| format!("{}{suffix}", value(e)));
        all.collect::<Vec<_>>().join(", ")
    };
    let ten = |e: u8| 10u64.pow(e.into());
    [
        ("TENS", list(&|e| (ten(e) as f64).to_bits())),
        ("TENTHS", list(&|e| TENTHS[usize::from(e)].to_bits())),
        ("WHOLE", list(&ten)),
        ("FITTING", list(&|e| (u64::MAX / ten(e)).min(1 << f64::MANTISSA_DIGITS))),
    ]
}

/// Whether a kernel adds up the packed values of a column before it uses them, for tiles stored as differences. Then each
/// SIMD group takes vectors of its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub enum Running {
    #[default]
    No,
    /// differences of at most [`NARROW_RUNNING_BITS`] bits, whose sums fit 32 bits
    Narrow,
    Wide,
}

/// 2048 values of so many bits add up to less than 2^32.
const NARROW_RUNNING_BITS: u32 = 21;

/// What a batch's kernel depends on besides the query.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default)]
pub struct Shape {
    /// per key, how many values it has; their product is how many groups
    pub dims: Vec<u64>,
    /// per column, whether a tile has more than 32 bits
    pub wide: Vec<bool>,
    /// per column, whether a tile has a delta
    pub delta: Vec<bool>,
    /// per column, what its tiles of differences need
    pub running: Vec<Running>,
    /// per column, whether a tile has runs
    pub runs: Vec<bool>,
    /// whether all batches add into one table of all groups (`batch::GroupTable`), rather than each threadgroup into its own
    pub shared: bool,
    /// and where those are too many for a place each, the bits of a group's number: the table is a hash table then
    /// ([`Scramble`])
    pub hashed: Option<u32>,
}

impl Shape {
    /// Of `columns` columns, none of which has had a tile yet.
    pub fn new(columns: usize) -> Self {
        Self {
            dims: Vec::new(),
            wide: vec![false; columns],
            delta: vec![false; columns],
            running: vec![Running::No; columns],
            runs: vec![false; columns],
            shared: false,
            hashed: None,
        }
    }

    /// Makes it one for a tile of `column` too, whose packed values are differences if `running`.
    pub fn add_tile(&mut self, column: usize, bits: u32, delta: i64, running: bool) {
        // no bits add up to nothing
        if running && bits > 0 {
            let needs = if bits > NARROW_RUNNING_BITS {
                Running::Wide
            } else {
                Running::Narrow
            };
            self.running[column] = self.running[column].max(needs);
        }
        self.wide[column] |= bits > 32;
        self.delta[column] |= delta != 0;
    }

    /// Makes it one for the tiles of `other` too. The kernel of a shape also runs batches that need less of it.
    pub fn add(&mut self, other: &Shape) {
        for (own, other) in [
            (&mut self.wide, &other.wide),
            (&mut self.delta, &other.delta),
            (&mut self.runs, &other.runs),
        ] {
            for (own, other) in own.iter_mut().zip(other) {
                *own |= other;
            }
        }
        for (own, other) in self.running.iter_mut().zip(&other.running) {
            *own = (*own).max(*other);
        }
    }

    /// Vectors a threadgroup should have at least: 16 rows a thread, or reducing the sums costs more than the rows
    /// (`query::ROWS_PER_THREAD`); and where each SIMD group has its own, one for each.
    #[cfg(target_os = "macos")]
    pub(crate) fn vectors_per_threadgroup(&self) -> usize {
        if self.running.iter().all(|&r| r == Running::No) {
            2
        } else {
            SIMDS
        }
    }

    /// An error where it is not one of `query`'s batches.
    pub(crate) fn check(&self, query: &ScanQuery) -> Result<(), String> {
        let n = query.columns;
        let columns = [self.wide.len(), self.delta.len(), self.running.len(), self.runs.len()];
        if self.dims.len() != query.keys.len() || columns != [n; 4] {
            return Err("a shape of another query".into());
        }
        for c in (0..n).filter(|&c| query.lookup[c]) {
            if self.running[c] != Running::No {
                return Err("codes stored as differences".into());
            }
            if self.runs[c] {
                // their tile has one place for where the table starts and how many runs there are
                return Err("codes stored as runs".into());
            }
        }
        if (0..n).any(|c| query.is_double(c) && (self.running[c] != Running::No || self.delta[c])) {
            return Err("numbers stored as differences".into());
        }
        if let Some(bits) = self.hashed
            && (!self.shared || !Scramble::BITS.contains(&bits) || self.groups() > 1 << bits)
        {
            return Err(format!("{} groups by {bits} bits", self.groups()));
        }
        Ok(())
    }

    pub fn groups(&self) -> usize {
        self.dims.iter().fold(1, |groups, &d| groups.saturating_mul(d as usize))
    }
}

/// How a hash table finds the place of a group's number, of `bits` bits: the number is mixed into another one of as many
/// bits, which no other number gives. Its highest bits are the first place to look at, and the rest, with how many places
/// further the group is, fit the one word that says which group has a place. So a single atomic exchange takes a place (the
/// GPUs of Apple's M1 have none of 64 bits), and nothing ever has to wait for another thread. As the highest bits choose,
/// a table of twice the places has the groups in the same order.
#[derive(Debug, Clone, Copy)]
pub struct Scramble {
    bits: u32,
}

impl Scramble {
    /// The bits a number can have: at most what the word and 2^[`Self::MIN_PLACES`] places tell apart.
    pub const BITS: std::ops::RangeInclusive<u32> = 32..=46;
    /// The bits of the places, at least.
    pub const MIN_PLACES: u32 = 20;
    /// A place's word where a group has it.
    pub(crate) const TAKEN: u32 = 1 << 31;
    /// How many places are looked at before the table counts as full.
    pub(crate) const PROBES: u32 = 1 << Self::PROBE_BITS;
    pub(crate) const PROBE_BITS: u32 = 8;
    const REST_BITS: u32 = 31 - Self::PROBE_BITS;
    const FACTORS: [u64; 2] = [0x9E37_79B9_7F4A_7C15, 0xBF58_476D_1CE4_E5B9];
    /// What undoes multiplying by each, the last first.
    const INVERSES: [u64; 2] = [Self::inverse(Self::FACTORS[1]), Self::inverse(Self::FACTORS[0])];

    /// The number that gives 1 with odd `factor`: each step of Newton's doubles how many of its bits are right, from 3.
    const fn inverse(factor: u64) -> u64 {
        let mut x = factor;
        let mut step = 0;
        while step < 5 {
            x = x.wrapping_mul(2u64.wrapping_sub(factor.wrapping_mul(x)));
            step += 1;
        }
        x
    }

    pub fn new(bits: u32) -> Self {
        assert!(Self::BITS.contains(&bits), "{bits} bits");
        Self { bits }
    }

    /// The fewest bits of places with which a word tells the groups apart.
    pub fn min_places(self) -> u32 {
        (self.bits - Self::REST_BITS).max(Self::MIN_PLACES)
    }

    fn mask(self) -> u64 {
        (1 << self.bits) - 1
    }

    pub fn mixed(self, number: u64) -> u64 {
        let shift = self.bits.div_ceil(2);
        let x = Self::FACTORS.iter().fold(number, |x, factor| {
            (x ^ (x >> shift)).wrapping_mul(*factor) & self.mask()
        });
        x ^ (x >> shift)
    }

    /// The number that [`Self::mixed`] made `x` of.
    pub fn number(self, x: u64) -> u64 {
        // a shift by half the bits undoes itself
        let shift = self.bits.div_ceil(2);
        let x = Self::INVERSES
            .iter()
            .fold(x, |x, inverse| (x ^ (x >> shift)).wrapping_mul(*inverse) & self.mask());
        x ^ (x >> shift)
    }

    /// Of a mixed number and `1 << places` places: the first to look at, and the word of its group there.
    pub(crate) fn place(self, x: u64, places: u32) -> (u32, u32) {
        let rest = self.bits - places;
        let word = Self::TAKEN | ((x & ((1 << rest) - 1)) as u32) << Self::PROBE_BITS;
        ((x >> rest) as u32, word)
    }

    /// The mixed number of the group that has place `at` with `word`.
    pub(crate) fn at(self, at: u32, word: u32, places: u32) -> u64 {
        let first = at.wrapping_sub(word % Self::PROBES) & ((1 << places) - 1);
        u64::from(first) << (self.bits - places) | u64::from((word & !Self::TAKEN) >> Self::PROBE_BITS)
    }

    /// The statements that mix `x`, in Metal's language or WGSL, whose 64-bit numbers end in `suffix`.
    pub(crate) fn mixing(self, suffix: &str) -> String {
        let shift = self.bits.div_ceil(2);
        let mut steps = String::new();
        for factor in Self::FACTORS {
            let _ = write!(
                steps,
                "x = x ^ (x >> {shift}u); x = (x * {factor}{suffix}) & {}{suffix}; ",
                self.mask()
            );
        }
        let _ = write!(steps, "x = x ^ (x >> {shift}u);");
        steps
    }
}

/// What the kernel counts of a batch that adds into a hash table: groups new to the table, rows with a value outside its
/// range, and rows the table was too full for.
pub const COUNTS: usize = 3;

/// A column of a vector: value `row` is `base + row * delta + packed[row]`, wrapping, where `packed[row]` is the `bits`
/// bits from bit `first + row * bits` at `address`; with `running` (`form` 1), all of `packed[0..=row]` added up. A column of `DOUBLE`s has two tiles
/// of [`DOUBLE_ROWS`] rows, one after the other.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Tile {
    pub address: u64,
    pub base: i64,
    pub delta: i64,
    pub bits: u32,
    pub first: u32,
    /// of a lookup, where its table starts; with `runs`, the last of the packed values; of [`Form::Decimals`], the factor, and
    /// from bit 8 on the exponent
    pub table: u32,
    /// 0 or 1; of `DOUBLE`s, their [`Form`]
    pub form: u32,
    /// 0, or where words say which run each row is in, whose packed value it has: two for every 32 rows, a bit for each
    /// that starts a run and how many runs start before them. Of [`Form::Decimals`] the bits are for rows with another value
    /// than the packed one, and those values come after the words, as keys
    pub runs: u64,
}

/// Which of the words of a group's largest values in a [`Shape::shared`] table is the first of value `at`, where the bits of
/// `wide` say which have two.
pub(crate) fn largest_word(wide: u64, at: usize) -> usize {
    let before = 1u64.checked_shl(at as u32).map_or(u64::MAX, |bit| bit - 1);
    at + (wide & before).count_ones() as usize
}

impl ScanQuery {
    /// Whether column `c` is of `DOUBLE`s.
    pub fn is_double(&self, c: usize) -> bool {
        self.doubles.get(c) == Some(&true)
    }

    /// Where the tiles of column `c` start among those of a vector.
    pub(crate) fn tile_of(&self, c: usize) -> usize {
        c + (0..c).filter(|&c| self.is_double(c)).count()
    }

    /// How many tiles a vector has.
    pub(crate) fn tiles(&self) -> usize {
        self.tile_of(self.columns)
    }

    /// The value of slot `slot` of a group that a kernel wrote as `value`.
    pub(crate) fn value_of(&self, slot: usize, value: u64) -> i128 {
        if slot > self.sums.len() {
            value.into()
        } else {
            (value as i64).into()
        }
    }

    /// Slots of a group: its rows, then its sums, then its largest values.
    pub fn per_group(&self) -> usize {
        1 + self.sums.len() + self.largest.len()
    }

    /// Puts together two values of slot `slot` of a group.
    pub fn combine(&self, slot: usize, a: i128, b: i128) -> i128 {
        if slot > self.sums.len() { a.max(b) } else { a + b }
    }

    /// Its programs, in the order the kernel has them.
    fn programs(&self) -> impl Iterator<Item = &Program> {
        let largest = self.largest.iter().flat_map(|l| [&l.value].into_iter().chain(&l.valid));
        self.filter.iter().chain(&self.keys).chain(&self.sums).chain(largest)
    }

    /// All slots: those of each group, then the rows that passed the filter, which the groups' rows must add up to.
    pub fn slots(&self, groups: usize) -> usize {
        groups.saturating_mul(self.per_group()).saturating_add(1)
    }

    /// Words of a group in a table of [`Shape::shared`]: its rows, then two for each sum, then one for each largest value, or
    /// two (the low one first) where it is wide.
    pub fn shared_words(&self) -> usize {
        1 + 2 * self.sums.len() + largest_word(self.wide(), self.largest.len())
    }

    /// Which of its largest values are wide, a bit for each.
    pub(crate) fn wide(&self) -> u64 {
        let bits = self.largest.iter().take(64).enumerate();
        bits.fold(0, |wide, (at, l)| wide | u64::from(l.size.is_wide()) << at)
    }

    /// Whether the rows have to be read again where threads share a group's values, for the low words of wide ones.
    pub(crate) fn refines(&self) -> bool {
        self.wide() != 0
    }

    /// Words of such a table: after the groups', how many rows that passed the filter are in none.
    pub fn shared_table(&self, groups: usize) -> Option<usize> {
        // the kernel counts them in 32 bits
        let words = groups.checked_mul(self.shared_words())?.checked_add(1)?;
        u32::try_from(words).is_ok().then_some(words)
    }

    /// Words of a place in a hash table: which group has it, then the words of a group.
    pub fn hashed_words(&self) -> usize {
        1 + self.shared_words()
    }

    /// Words of a hash table of `1 << places` places.
    pub fn hashed_table(&self, places: u32) -> Option<usize> {
        let words = 1usize.checked_shl(places)?.checked_mul(self.hashed_words())?;
        u32::try_from(words).is_ok().then_some(words)
    }

    /// Whether a thread keeps all the groups' sums.
    pub fn masked(&self, groups: usize) -> bool {
        self.slots(groups) <= MAX_MASKED_SLOTS
    }

    /// An error where the query names what is not there, or goes deeper than the interpreter would.
    pub fn check(&self) -> Result<(), String> {
        if self.columns == 0 || self.columns > 64 || self.lookup.len() != self.columns {
            return Err(format!("{} columns", self.columns));
        }
        if self.doubles.len() > self.columns || (0..self.columns).any(|c| self.is_double(c) && self.lookup[c]) {
            return Err("codes that are numbers".into());
        }
        if self.largest.len() > 64 {
            return Err(format!("{} largest values", self.largest.len()));
        }
        let unsorted = |list: &Vec<i64>| list.is_empty() || !list.is_sorted_by(|a, b| a < b);
        if self.lists.iter().any(unsorted) || self.lists.iter().map(Vec::len).sum::<usize>() > MAX_LISTED {
            return Err("a list that is empty, not sorted or too long".into());
        }
        for program in self.programs() {
            program.check(self.columns)?;
            let missing = |op: &Op| matches!(op, Op::In(list) if usize::from(*list) >= self.lists.len());
            if program.0.iter().any(missing) {
                return Err("a list that is not there".into());
            }
        }
        Ok(())
    }

    /// The constants of its programs, in the order the kernel numbers them, then its lists: they are arguments, so that the
    /// same query with other constants, or with longer lists, has the same kernel.
    pub fn constants(&self) -> Vec<i64> {
        let of_op = |op: &Op| match op {
            Op::Constant(_) => 1,
            Op::DivBy(_) | Op::In(_) => 2,
            _ => 0,
        };
        let numbered: usize = self.programs().flat_map(|p| &p.0).map(of_op).sum();
        let mut constants: Vec<i64> = self
            .programs()
            .flat_map(|p| &p.0)
            .flat_map(|op| match *op {
                Op::Constant(k) => [Some(k), None],
                // and 2^64 divided by it, for the GPU to multiply by: it takes far longer to divide
                Op::DivBy(by) => [Some(by), Some((u64::MAX / by.max(1) as u64) as i64)],
                // where its list starts and how long it is
                Op::In(list) => {
                    let list = usize::from(list);
                    let start = numbered + self.lists.iter().take(list).map(Vec::len).sum::<usize>();
                    [
                        Some(start as i64),
                        Some(self.lists.get(list).map_or(0, Vec::len) as i64),
                    ]
                }
                _ => [None; 2],
            })
            .flatten()
            .collect();
        constants.extend(self.lists.iter().flatten());
        if constants.is_empty() {
            // a buffer has to have something in it
            constants.push(0);
        }
        constants
    }
}

/// `program` as an expression of `ulong`s `c0`, `c1`, ... and constants `k[0]`, `k[1]`, ...
fn expression(program: &Program, constants: &mut usize) -> Result<String, String> {
    let mut stack: Vec<String> = Vec::new();
    for op in &program.0 {
        let value = match op {
            Op::Column(c) => format!("c{c}"),
            Op::Constant(_) => {
                *constants += 1;
                format!("k[{}]", *constants - 1)
            }
            Op::Neg => format!("(0ul - {})", stack.pop().ok_or("an op without operands")?),
            Op::Not => format!("ulong({} == 0)", stack.pop().ok_or("an op without operands")?),
            Op::DivBy(_) => {
                *constants += 2;
                let of = stack.pop().ok_or("an op without operands")?;
                format!("divided({of}, k[{}], k[{}])", *constants - 2, *constants - 1)
            }
            Op::Month => format!("month_of({})", stack.pop().ok_or("an op without operands")?),
            Op::DayOfMonth => format!("day_of_month({})", stack.pop().ok_or("an op without operands")?),
            Op::DayOfYear => format!("day_of_year({})", stack.pop().ok_or("an op without operands")?),
            Op::In(_) => {
                *constants += 2;
                let of = stack.pop().ok_or("an op without operands")?;
                format!(
                    "one_of({of}, k, uint(k[{}]), uint(k[{}]))",
                    *constants - 2,
                    *constants - 1
                )
            }
            Op::Select => {
                let mut pop = || stack.pop().ok_or("an op without operands");
                let (chosen, then, otherwise) = (pop()?, pop()?, pop()?);
                format!("select({otherwise}, {then}, {chosen} != 0)")
            }
            op => {
                let b = stack.pop().ok_or("an op without operands")?;
                let a = stack.pop().ok_or("an op without operands")?;
                let compare = |sign: &str| format!("ulong(as_type<long>({a}) {sign} as_type<long>({b}))");
                match op {
                    Op::Add => format!("({a} + {b})"),
                    Op::Sub => format!("({a} - {b})"),
                    Op::Mul => format!("({a} * {b})"),
                    Op::Lt => compare("<"),
                    Op::Le => compare("<="),
                    Op::Gt => compare(">"),
                    Op::Ge => compare(">="),
                    Op::Eq => format!("ulong({a} == {b})"),
                    Op::Ne => format!("ulong({a} != {b})"),
                    Op::And => format!("ulong(({a} != 0) & ({b} != 0))"),
                    Op::Or => format!("ulong(({a} != 0) | ({b} != 0))"),
                    Op::Column(_)
                    | Op::Constant(_)
                    | Op::Neg
                    | Op::Not
                    | Op::DivBy(_)
                    | Op::Month
                    | Op::DayOfMonth
                    | Op::DayOfYear
                    | Op::In(_)
                    | Op::Select => {
                        unreachable!("handled above")
                    }
                }
            }
        };
        stack.push(value);
    }
    match (stack.pop(), stack.is_empty()) {
        (Some(value), true) => Ok(value),
        _ => Err("a program that leaves more or less than a value".into()),
    }
}

const HEAD: &str = "#include <metal_stdlib>
using namespace metal;
struct Tile { device const uint *data; ulong base; ulong delta; uint bits; uint first; uint table; uint form;
    device const uint2 *runs; };
// `x` / `by` rounded down, of signed numbers: what `inverse` gives is that or 1 less
static inline ulong one_of(ulong x, constant ulong *k, uint at, uint count) {
    // the last value that is not above x, of a sorted list
    while (count > 1) {
        uint half_of = count / 2;
        at = as_type<long>(k[at + half_of]) <= as_type<long>(x) ? at + half_of : at;
        count -= half_of;
    }
    return ulong(k[at] == x);
}
static inline ulong divided(ulong x, ulong by, ulong inverse) {
    ulong sign = as_type<ulong>(as_type<long>(x) >> 63), n = x ^ sign, q = mulhi(n, inverse);
    return (q + ulong(n - q * by >= by)) ^ sign;
}
// as `query::from_march` and what uses it
static inline uint2 from_march(ulong days) {
    uint z = uint(days) + 719468, era = z / 146097, day = z - era * 146097;
    uint year = (day - day / 1460 + day / 36524 - day / 146096) / 365;
    uint of_year = day - (365 * year + year / 4 - year / 100);
    return uint2(era * 400 + year, of_year);
}
static inline ulong month_of(ulong days) {
    uint2 at = from_march(days);
    return ulong(at.x * 12 + (5 * at.y + 2) / 153 + 2);
}
static inline ulong day_of_month(ulong days) {
    uint of_year = from_march(days).y;
    return ulong(of_year - (153 * ((5 * of_year + 2) / 153) + 2) / 5 + 1);
}
static inline ulong day_of_year(ulong days) {
    uint2 at = from_march(days);
    bool leap = at.x % 4 == 0 && (at.x % 100 != 0 || at.x % 400 == 0);
    return ulong(at.y >= 306 ? at.y - 305 : at.y + 60 + uint(leap));
}
static inline ulong narrow(Tile t, uint i) {
    uint at = t.first + i * t.bits, shift = at & 31;
    device const uint *p = t.data + (at >> 5);
    ulong x = ulong(p[0]);
    if (shift + t.bits > 32) x |= ulong(p[1]) << 32;
    return (x >> shift) & ((1ul << t.bits) - 1);
}
static inline ulong wide(Tile t, uint i) {
    uint at = t.first + i * t.bits, shift = at & 31;
    device const uint *p = t.data + (at >> 5);
    ulong x = ulong(p[0]) >> shift;
    if (shift + t.bits > 32) x |= ulong(p[1]) << (32 - shift);
    if (shift + t.bits > 64) x |= ulong(p[2]) << (64 - shift);
    return t.bits < 64 ? x & ((1ul << t.bits) - 1) : x;
}
static inline uint run(Tile t, uint i) {
    if (t.runs == nullptr) return i;
    uint2 word = t.runs[i >> 5];
    return min(word.y + popcount(word.x << (31 - (i & 31))) - 1, t.table);
}
static inline ulong upto(ulong x) {
    return ulong(simd_prefix_inclusive_sum(uint(x) & 0x3FFFFFu))
        + (ulong(simd_prefix_inclusive_sum(uint(x >> 22) & 0x1FFFFFu)) << 22)
        + (ulong(simd_prefix_inclusive_sum(uint(x >> 43))) << 43);
}
";

/// What a kernel with `DOUBLE`s has too: they are made of their stored form in integers, as Metal has no `double`. Every step
/// rounds to the nearest, and to the even one of two, as the CPU does. No number here is 0, infinite, NaN or too small for
/// 53 bits, but for the integer 0.
const DOUBLES: &str = "static inline ulong rounded(ulong exponent, ulong x, bool more) {
    ulong rest = x & 0x7FFul, q = x >> 11;
    return (exponent << 52) + q + ulong(rest > 0x400ul || (rest == 0x400ul && (more || (q & 1) != 0)));
}
static inline ulong times(ulong a, ulong b) {
    ulong x = (a << 11) | (1ul << 63), y = (b << 11) | (1ul << 63), high = mulhi(x, y), low = x * y;
    ulong exponent = (a >> 52) + (b >> 52) - 1023;
    if ((high >> 63) == 0) { high = (high << 1) | (low >> 63); low <<= 1; exponent -= 1; }
    return rounded(exponent, high, low != 0);
}
static inline ulong decimal(ulong x, uint powers) {
    if (x == 0) return 0;
    bool below = (x >> 63) != 0;
    ulong of = below ? 0ul - x : x;
    // most products fit 64 bits, and are then rounded once
    bool fits = of <= FITTING[powers & 0xFF];
    if (fits) of *= WHOLE[powers & 0xFF];
    ulong zeros = clz(of), y = rounded(1085 - zeros, of << zeros, false);
    if (!fits) y = times(y, TENS[powers & 0xFF]);
    y = times(y, TENTHS[powers >> 8]);
    return below ? 0ul - y : y;
}
static inline ulong key_of(ulong bits) {
    ulong of = bits & ~(1ul << 63);
    if (of > 0x7FF0000000000000ul) return 0x7FF8000000000000ul;
    return (bits >> 63) != 0 ? 0ul - of : of;
}
static inline ulong number(Tile t, uint i) {
    if (t.form == 1) {
        if (t.runs != nullptr) {
            uint2 word = t.runs[i >> 5];
            if ((word.x >> (i & 31) & 1) != 0) {
                uint2 key = t.runs[32 + word.y + popcount(word.x << (31 - (i & 31))) - 1];
                return ulong(key.x) | ulong(key.y) << 32;
            }
        }
        return decimal(t.base + UNPACK(t, i), t.table);
    }
    ulong x = t.base + UNPACK(t, run(t, i));
    return t.form == 2 ? key_of(x) : x;
}
";

/// Which of the packed values of column `c` row `i` has.
fn place_of_row(shape: &Shape, c: usize) -> String {
    if shape.runs[c] {
        format!("run(t{c}, i)")
    } else {
        "i".into()
    }
}

/// SIMD groups of a threadgroup.
const SIMDS: usize = THREADS / LANES;

/// Opens the loop over a vector's rows in a kernel with `running` columns, where each SIMD group has vectors of its own: so
/// what comes before its 32 rows is the sum it had after the 32 before. `live` are the rows `i` before `count` (the other
/// lanes read row 0). `r0`, `r1`, ... are the running sums of the columns, or the packed values alone in tiles that are of no
/// differences.
fn running_head(s: &mut String, shape: &Shape, running: &[usize]) {
    let word = |c: usize| match shape.running[c] {
        Running::Wide => "ulong",
        _ => "uint",
    };
    for &c in running {
        let _ = writeln!(s, "        {} carry{c} = 0;", word(c));
    }
    let _ = writeln!(
        s,
        "        for (uint start = 0; start < count; start += {LANES}) {{
            bool live = start + lane < count; uint i = live ? start + lane : 0;"
    );
    for &c in running {
        let unpack = if shape.wide[c] { "wide" } else { "narrow" };
        let (prefix, last) = match shape.running[c] {
            // Metal hands 32 bits from lane to lane
            Running::Wide => (
                "upto",
                format!("as_type<ulong>(simd_broadcast(as_type<uint2>(sum{c}), {}))", LANES - 1),
            ),
            _ => (
                "simd_prefix_inclusive_sum",
                format!("simd_broadcast(sum{c}, {})", LANES - 1),
            ),
        };
        let _ = writeln!(
            s,
            "            {0} d{c} = live ? {0}({unpack}(t{c}, {1})) : 0;
            {0} sum{c} = carry{c} + {prefix}(d{c}); carry{c} = {last};
            ulong r{c} = t{c}.form ? ulong(sum{c}) : ulong(d{c});",
            word(c),
            place_of_row(shape, c)
        );
    }
}

/// The function that unpacks the values of `DOUBLE`s in a kernel for `shape`, all of them with the same.
pub(crate) fn unpack_doubles(query: &ScanQuery, shape: &Shape) -> &'static str {
    let wide = (0..query.columns).any(|c| query.is_double(c) && shape.wide[c]);
    if wide { "wide" } else { "narrow" }
}

fn word_of(size: Size) -> &'static str {
    if size.is_wide() { "ulong" } else { "uint" }
}

/// Which of a group's words is the (low) one of largest value `at`: in a `shared` table, or in a threadgroup's, whose slots are
/// all of two.
pub(crate) fn largest_at(query: &ScanQuery, shared: bool, at: usize) -> usize {
    let sums = query.sums.len();
    match shared {
        true => 1 + 2 * sums + largest_word(query.wide(), at),
        false => 2 * (1 + sums + at),
    }
}

/// What a row of the group at `at` does when the rows are read again: where its value has the high word that is the group's
/// largest, its low word counts.
fn refined(s: &mut String, query: &ScanQuery, shared: bool) {
    s.push_str("            if (refine != 0) {\n");
    for a in (0..query.largest.len()).filter(|&a| query.largest[a].size.is_wide()) {
        let low = largest_at(query, shared, a);
        let _ = writeln!(
            s,
            "              if (m{a} != 0 && atomic_load_explicit(&table[at + {}], memory_order_relaxed) == uint(m{a} >> 32))
                atomic_fetch_max_explicit(&table[at + {low}], uint(m{a}), memory_order_relaxed);",
            low + 1
        );
    }
    s.push_str("              continue;\n            }\n");
}

/// The name of the generated kernel.
pub const KERNEL: &str = "scan";

/// The Metal source of `query`'s kernel for batches of `shape`.
///
/// Its buffers: the tiles (vector by vector, a tile a column), the rows of each vector, the constants, the lookup
/// tables, the partial sums it writes (per threadgroup its slots, each as two words) or the table of all groups
/// ([`Shape::shared`]), how many vectors there are, and for such a table which groups to add to: the first, and how many.
/// Of a hash table those are places, and then come the bits of how many there are, and a buffer for the batch's [`COUNTS`].
/// The last of those four words is 1 where the kernel reads the rows again for wide largest values, which it does once no other
/// kernel adds into the table.
pub fn source(query: &ScanQuery, shape: &Shape) -> Result<String, String> {
    query.check()?;
    let n = query.columns;
    shape.check(query)?;
    let running: Vec<usize> = (0..n).filter(|&c| shape.running[c] != Running::No).collect();
    let groups = shape.groups();
    let per_group = query.per_group();
    let slots = query.slots(groups);
    if groups == 0 || (!shape.shared && slots > MAX_SLOTS) {
        return Err(format!("{slots} sums"));
    }
    let shared_table = match shape.hashed {
        None => query.shared_table(groups).ok_or_else(|| format!("{groups} groups"))?,
        Some(_) => 1,
    };
    let masked = !shape.shared && query.masked(groups);
    // read the rows a second time, with `refine` 1
    let refines = query.refines() && !masked;
    let mut constants = 0;
    let filter = query
        .filter
        .as_ref()
        .map(|f| expression(f, &mut constants))
        .transpose()?;
    let keys = query
        .keys
        .iter()
        .map(|k| expression(k, &mut constants))
        .collect::<Result<Vec<_>, _>>()?;
    let sums = query
        .sums
        .iter()
        .map(|s| expression(s, &mut constants))
        .collect::<Result<Vec<_>, _>>()?;
    let mut largest = Vec::new();
    for l in &query.largest {
        let value = expression(&l.value, &mut constants)?;
        let valid = l.valid.as_ref().map(|v| expression(v, &mut constants)).transpose()?;
        largest.push((value, valid, l.size));
    }

    let mut s = String::from(HEAD);
    if (0..n).any(|c| query.is_double(c)) {
        for (name, values) in powers_of_ten("ul") {
            let _ = writeln!(s, "constant ulong {name}[{}] = {{{values}}};", MAX_EXPONENT + 1);
        }
        s.push_str(&DOUBLES.replace("UNPACK", unpack_doubles(query, shape)));
    }
    if shape.hashed.is_some() {
        let _ = write!(
            s,
            "uint place_of(device atomic_uint *table, uint first, uint word, uint mask, thread uint &taken) {{
    for (uint d = 0; d < {}; d++) {{
        uint at = ((first + d) & mask) * {}, own = word | d;
        uint seen = atomic_load_explicit(&table[at], memory_order_relaxed);
        while (seen == 0) {{
            if (atomic_compare_exchange_weak_explicit(&table[at], &seen, own, memory_order_relaxed, memory_order_relaxed)) {{
                taken += 1; seen = own;
            }}
        }}
        if (seen == own) return at;
    }}
    return ~0u;
}}
",
            Scramble::PROBES,
            query.hashed_words()
        );
    }
    // writing to a String does not fail
    let _ = write!(
        s,
        "kernel void {KERNEL}(device const Tile *tiles [[buffer(0)]], device const uint *rows [[buffer(1)]],
    constant ulong *k [[buffer(2)]], device const uint *tables [[buffer(3)]], device {} [[buffer(4)]],
    constant uint &vectors [[buffer(5)]], constant uint4 &range [[buffer(6)]],{} uint tid [[thread_index_in_threadgroup]],
    uint tg [[threadgroup_position_in_grid]], uint ntg [[threadgroups_per_grid]],
    uint lane [[thread_index_in_simdgroup]], uint simd [[simdgroup_index_in_threadgroup]]) {{
",
        if shape.shared {
            "atomic_uint *table"
        } else {
            "uint *out"
        },
        if shape.hashed.is_some() {
            " device atomic_uint *counts [[buffer(7)]],"
        } else {
            ""
        }
    );
    if masked {
        s.push_str("    uint passed = 0;\n");
        for g in 0..groups {
            let _ = writeln!(s, "    uint n{g} = 0;");
            for a in 0..sums.len() {
                let _ = writeln!(s, "    ulong s{g}_{a} = 0;");
            }
            for (a, (.., size)) in largest.iter().enumerate() {
                let _ = writeln!(s, "    {} m{g}_{a} = 0;", word_of(*size));
            }
        }
    } else if shape.shared {
        s.push_str("    uint passed = 0, found = 0, taken = 0, full = 0;\n");
        if refines {
            s.push_str("    uint refine = range.w;\n");
        }
    } else {
        let _ = write!(
            s,
            "    threadgroup atomic_uint table[{}];
    for (uint i = tid; i < {0}; i += {THREADS}) atomic_store_explicit(&table[i], 0, memory_order_relaxed);
    threadgroup_barrier(mem_flags::mem_threadgroup);
    uint passed = 0;
",
            2 * slots
        );
        if refines {
            s.push_str(
                "    for (uint refine = 0; refine < 2; refine++) {
    if (refine != 0) threadgroup_barrier(mem_flags::mem_threadgroup);\n",
            );
        }
    }
    if running.is_empty() {
        s.push_str("    for (uint v = tg; v < vectors; v += ntg) {\n");
    } else {
        let _ = writeln!(
            s,
            "    for (uint v = tg * {SIMDS} + simd; v < vectors; v += ntg * {SIMDS}) {{"
        );
    }
    s.push_str("        uint count = rows[v];\n");
    let per_vector = query.tiles();
    for c in 0..n {
        let at = query.tile_of(c);
        let _ = writeln!(s, "        Tile t{c} = tiles[v * {per_vector} + {at}];");
        if query.is_double(c) {
            let _ = writeln!(s, "        Tile u{c} = tiles[v * {per_vector} + {}];", at + 1);
        }
    }
    if running.is_empty() {
        let _ = writeln!(s, "        for (uint i = tid; i < count; i += {THREADS}) {{");
    } else {
        running_head(&mut s, shape, &running);
    }
    for c in 0..n {
        if query.is_double(c) {
            let _ = writeln!(
                s,
                "            ulong c{c} = number(i < {DOUBLE_ROWS} ? t{c} : u{c}, i & {});",
                DOUBLE_ROWS - 1
            );
            continue;
        }
        let unpack = if shape.wide[c] { "wide" } else { "narrow" };
        let at = place_of_row(shape, c);
        if query.lookup[c] {
            let _ = writeln!(
                s,
                "            ulong c{c} = ulong(tables[t{c}.table + uint({unpack}(t{c}, {at}))]);"
            );
        } else {
            let delta = if shape.delta[c] {
                format!(" + t{c}.delta * ulong(i)")
            } else {
                String::new()
            };
            let packed = match shape.running[c] {
                Running::No => format!("{unpack}(t{c}, {at})"),
                // `running_head` has it
                _ => format!("r{c}"),
            };
            let _ = writeln!(s, "            ulong c{c} = t{c}.base{delta} + {packed};");
        }
    }
    let _ = writeln!(
        s,
        "            bool pass = {}{};",
        filter.map_or("true".into(), |f| format!("{f} != 0")),
        if running.is_empty() { "" } else { " && live" }
    );
    // a key outside its values must not land in another group: the row then is in none, and the counts tell
    let mut stride = groups;
    let wide = shape.hashed.is_some();
    let mut group = String::from(if wide { "0ul" } else { "0u" });
    let mut inside = String::from("true");
    for (at, (key, dim)) in keys.iter().zip(&shape.dims).enumerate() {
        stride /= *dim as usize;
        let _ = writeln!(s, "            ulong key{at} = {key};");
        let _ = match wide {
            true => write!(group, " + key{at} * {stride}ul"),
            false => write!(group, " + uint(key{at}) * {stride}u"),
        };
        let _ = write!(inside, " && key{at} < {dim}ul");
    }
    for (a, (value, valid, size)) in largest.iter().enumerate() {
        let valid = valid.as_ref().map_or("true".into(), |v| format!("{v} != 0"));
        // 0 wraps to far outside
        let _ = writeln!(
            s,
            "            ulong x{a} = {value}; bool has{a} = {valid}; {0} m{a} = has{a} ? {0}(x{a}) : 0;",
            word_of(*size)
        );
        let _ = write!(inside, " && !(has{a} && x{a} - 1 >= {}ul)", size.most());
    }
    s.push_str(if refines {
        "            passed += uint(pass && refine == 0);\n"
    } else {
        "            passed += uint(pass);\n"
    });
    if masked {
        let _ = writeln!(
            s,
            "            bool in = pass && {inside};\n            uint g = {group};"
        );
        for (a, sum) in sums.iter().enumerate() {
            let _ = writeln!(s, "            ulong v{a} = {sum};");
        }
        for g in 0..groups {
            let _ = writeln!(
                s,
                "            {{ bool m = in && g == {g}u; ulong mask = m ? ~0ul : 0ul; n{g} += uint(m);"
            );
            for a in 0..sums.len() {
                let _ = writeln!(s, "              s{g}_{a} += v{a} & mask;");
            }
            for (a, (.., size)) in largest.iter().enumerate() {
                let word = word_of(*size);
                let _ = writeln!(s, "              m{g}_{a} = max(m{g}_{a}, m{a} & {word}(mask));");
            }
            s.push_str("            }\n");
        }
    } else if shape.shared {
        let _ = writeln!(
            s,
            "            if (!(pass && {inside})) continue;\n            found += {};",
            if refines { "uint(refine == 0)" } else { "1" }
        );
        if let Some(bits) = shape.hashed {
            // a group's words come after the one that says whose they are
            let _ = writeln!(
                s,
                "            ulong x = {group}; {}
            uint rest = {bits}u - range.z, first = uint(x >> rest);
            if (first - range.x >= range.y) continue;
            uint word = {}u | (uint(x & ((1ul << rest) - 1ul)) << {});
            uint at = place_of(table, first, word, (1u << range.z) - 1u, taken);
            if (at == ~0u) {{ full += 1; continue; }}
            at += 1;",
                Scramble::new(bits).mixing("ul"),
                Scramble::TAKEN,
                Scramble::PROBE_BITS
            );
        } else {
            let _ = writeln!(
                s,
                "            uint g = {group};
            if (g - range.x >= range.y) continue;
            uint at = g * {};",
                query.shared_words()
            );
        }
        if refines {
            refined(&mut s, query, true);
        }
        s.push_str("            atomic_fetch_add_explicit(&table[at], 1u, memory_order_relaxed);\n");
        for (a, sum) in sums.iter().enumerate() {
            let low = 1 + 2 * a;
            // most sums are of small values, whose high words are 0, and a row that a condition leaves out adds nothing:
            // fewer atomic additions
            let _ = writeln!(
                s,
                "            {{ ulong x = {sum}; uint low = uint(x), high = uint(x >> 32);
              if (low != 0) {{ uint old = atomic_fetch_add_explicit(&table[at + {low}], low, memory_order_relaxed);
                high += old + low < old ? 1u : 0u; }}
              if (high != 0) atomic_fetch_add_explicit(&table[at + {}], high, memory_order_relaxed); }}",
                low + 1
            );
        }
        for (a, (.., size)) in largest.iter().enumerate() {
            let low = largest_at(query, true, a);
            // a batch before this one may have left the low word of a smaller value
            let _ = match size.is_wide() {
                true => writeln!(
                    s,
                    "            {{ uint high = uint(m{a} >> 32);
              if (high != 0 && atomic_fetch_max_explicit(&table[at + {}], high, memory_order_relaxed) < high)
                atomic_store_explicit(&table[at + {low}], 0u, memory_order_relaxed); }}",
                    low + 1
                ),
                false => writeln!(
                    s,
                    "            if (m{a} != 0) atomic_fetch_max_explicit(&table[at + {low}], m{a}, memory_order_relaxed);"
                ),
            };
        }
    } else {
        let _ = writeln!(
            s,
            "            if (!(pass && {inside})) continue;\n            uint at = ({group}) * {};",
            2 * per_group
        );
        if refines {
            refined(&mut s, query, false);
        }
        s.push_str("            atomic_fetch_add_explicit(&table[at], 1u, memory_order_relaxed);\n");
        for (a, sum) in sums.iter().enumerate() {
            let low = 2 * (1 + a);
            let _ = writeln!(
                s,
                "            {{ ulong x = {sum}; uint low = uint(x), high = uint(x >> 32);
              if (low != 0) {{ uint old = atomic_fetch_add_explicit(&table[at + {low}], low, memory_order_relaxed);
                high += old + low < old ? 1u : 0u; }}
              if (high != 0) atomic_fetch_add_explicit(&table[at + {}], high, memory_order_relaxed); }}",
                low + 1
            );
        }
        for (a, (.., size)) in largest.iter().enumerate() {
            let low = largest_at(query, false, a);
            let (value, at) = match size.is_wide() {
                true => (format!("uint(m{a} >> 32)"), low + 1),
                false => (format!("m{a}"), low),
            };
            let _ = writeln!(
                s,
                "            if (m{a} != 0) atomic_fetch_max_explicit(&table[at + {at}], {value}, memory_order_relaxed);"
            );
        }
    }
    s.push_str("        }\n    }\n");
    if refines && !shape.shared {
        s.push_str("    }\n");
    }
    let total = slots - 1;
    if masked {
        // each SIMD group adds its lanes up in parts of at most 22 bits, which 32 lanes cannot overflow
        let simds = SIMDS;
        let _ = writeln!(s, "    threadgroup ulong sums[{}];", simds * slots);
        let mut count = |name: &str, slot: usize| {
            let _ = writeln!(
                s,
                "    {{ uint x = simd_sum({name}); if (lane == 0) sums[simd * {slots} + {slot}] = ulong(x); }}"
            );
        };
        count("passed", total);
        for g in 0..groups {
            count(&format!("n{g}"), g * per_group);
        }
        for g in 0..groups {
            for a in 0..sums.len() {
                let slot = g * per_group + 1 + a;
                let _ = writeln!(
                    s,
                    "    {{ ulong x = s{g}_{a}; uint p = simd_sum(uint(x) & 0x3FFFFFu), q = simd_sum(uint(x >> 22) & \
                     0x1FFFFFu), r = simd_sum(uint(x >> 43));
      if (lane == 0) sums[simd * {slots} + {slot}] = ulong(p) + (ulong(q) << 22) + (ulong(r) << 43); }}"
                );
            }
            for (a, (.., size)) in largest.iter().enumerate() {
                let slot = g * per_group + 1 + sums.len() + a;
                let x = match size.is_wide() {
                    true => format!(
                        "uint own = uint(m{g}_{a} >> 32), high = simd_max(own);
      ulong x = ulong(high) << 32 | simd_max(own == high ? uint(m{g}_{a}) : 0u);"
                    ),
                    false => format!("uint x = simd_max(m{g}_{a});"),
                };
                let _ = writeln!(
                    s,
                    "    {{ {x} if (lane == 0) sums[simd * {slots} + {slot}] = ulong(x); }}"
                );
            }
        }
        let add = if largest.is_empty() {
            "x += y".into()
        } else {
            let first = 1 + sums.len();
            format!("x = i < {total} && i % {per_group} >= {first} ? max(x, y) : x + y")
        };
        let _ = write!(
            s,
            "    threadgroup_barrier(mem_flags::mem_threadgroup);
    for (uint i = tid; i < {slots}; i += {THREADS}) {{
        ulong x = 0;
        for (uint j = 0; j < {simds}; j++) {{ ulong y = sums[j * {slots} + i]; {add}; }}
        out[2 * (tg * {slots} + i)] = uint(x);
        out[2 * (tg * {slots} + i) + 1] = uint(x >> 32);
    }}
}}
"
        );
    } else if shape.hashed.is_some() {
        s.push_str(
            "    if (taken != 0) atomic_fetch_add_explicit(&counts[0], taken, memory_order_relaxed);
    if (passed != found && range.x == 0) atomic_fetch_add_explicit(&counts[1], passed - found, memory_order_relaxed);
    if (full != 0) atomic_fetch_add_explicit(&counts[2], full, memory_order_relaxed);
}
",
        );
    } else if shape.shared {
        let _ = write!(
            s,
            "    if (passed != found && range.x == 0) atomic_fetch_add_explicit(&table[{}], passed - found, memory_order_relaxed);
}}
",
            shared_table - 1
        );
    } else {
        let _ = write!(
            s,
            "    atomic_fetch_add_explicit(&table[{}], passed, memory_order_relaxed);
    threadgroup_barrier(mem_flags::mem_threadgroup);
    for (uint i = tid; i < {}; i += {THREADS})
        out[tg * {1} + i] = atomic_load_explicit(&table[i], memory_order_relaxed);
}}
",
            2 * total,
            2 * slots
        );
    }
    Ok(s)
}
