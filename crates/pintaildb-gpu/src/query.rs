//! What the G1 kernels run (`docs/GPU_DESIGN.md` §5.5): a scan of a batch of rows that decodes the columns it uses,
//! a filter, a group key and sums, written as a plan of `u32` words that the Metal and Vulkan kernels both read
//! (`aggregate` and `reduce_partials`), and the same query on the CPU, which the kernels are checked against.
//!
//! A column is read where it is: values one after another, one value for every row, or the storage's bit-packed groups
//! (constant, constant delta and frame of reference; these kernels don't decode delta-FOR and RLE, which those of
//! `scan.rs` do, and a query with them is refused when it is built). Expressions are small stack programs ([`Op`]) on
//! 64-bit integers that wrap as the CPU's `wrapping_*` do: decimals are their scaled integers, dates their days. Sums
//! are 64-bit per workgroup and 128-bit once reduced, so they are exact as long as no workgroup's partial passes `i64`
//! (see [`Plan::rows_per_workgroup`]); the operator that uses this checks that with the columns' statistics.
//!
//! The plan's words (the kernels read them by these places):
//!
//! ```text
//! header (16 words): rows, columns, groups, aggregates, filter (start, length), key (start, length), mode,
//!                    column table start, aggregate table start, 5 unused
//! column (8 words):  type (0 i32, 1 i64), kind (0 flat, 1 constant, 2 bit-packed), region, byte offset,
//!                    group table start, constant low, constant high, group table length
//! aggregate:         program (start, length); length 0 is COUNT(*)
//! op:                opcode | argument << 8; a constant is followed by its low and high words
//! group table:       per 2048 rows: byte offset in the region, region | mode << 8
//! ```

use crate::bitpack::{GROUP_ROWS, GroupRef};

/// Threads of a workgroup of `aggregate` and `reduce_partials`.
pub const THREADS: u32 = 256;
/// The most workgroups `aggregate` runs: each adds up its share of the rows, a grid stride apart.
pub const MAX_WORKGROUPS: u32 = 1024;
/// The rows each thread adds up before a small batch gets more workgroups: a workgroup's sums cost the same to reduce
/// however few its rows (Q1 over 2^18 rows on an M1 Pro: 2.0 ms at 1 row a thread, 0.63 ms at 16, 0.92 ms at 64).
pub const ROWS_PER_THREAD: u32 = 16;
/// The deepest a program's stack may be.
pub const MAX_STACK: usize = 16;
/// The most ops of a program that are inside each other: each is two brackets of the kernel, and Metal's compiler takes no
/// more than 256 in each other.
pub const MAX_NESTED: usize = 64;
/// The most ops of a program: the GPU's compiler takes longer for each.
pub const MAX_OPS: usize = 1024;
/// Groups times aggregates up to which each thread keeps its own sums (a handful of groups: TPC-H Q1 has 4 times 6).
pub const MAX_PRIVATE_SLOTS: usize = 32;
/// Groups times aggregates up to which a workgroup keeps one table of sums in its shared memory (8 KiB).
pub const MAX_SHARED_SLOTS: usize = 1024;
/// Regions one query reads: Vulkan binds each as a buffer.
pub const MAX_REGIONS: usize = 4;

const HEADER: usize = 16;
const COLUMN_WORDS: usize = 8;

/// Bits of the word the kernels set where something was wrong (the first word of the results).
pub const ERROR_KEY: u32 = 1;
pub const ERROR_MODE: u32 = 2;
pub const ERROR_GROUP: u32 = 4;
pub const ERROR_OP: u32 = 8;

const MODE_CONSTANT: u32 = 2;
const MODE_CONSTANT_DELTA: u32 = 3;
const MODE_DELTA_FOR: u32 = 4;
const MODE_FOR: u32 = 5;

/// The type of a column's values.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Type {
    I32,
    I64,
}

impl Type {
    pub fn bytes(self) -> usize {
        match self {
            Type::I32 => 4,
            Type::I64 => 8,
        }
    }
}

/// A group of bit-packed rows: in which region, at which byte, and its mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GroupAt {
    pub region: u32,
    pub offset: u32,
    pub mode: u32,
}

impl GroupAt {
    /// The groups of a bit-packed segment of `rows` rows that starts at byte `at` of region `region`.
    pub fn of_segment(segment: &[u8], rows: usize, region: u32, at: u32) -> Result<Vec<Self>, String> {
        Ok(crate::bitpack::group_refs(segment, rows, 0)?
            .into_iter()
            .map(|GroupRef { offset, mode, .. }| GroupAt {
                region,
                offset: at + offset,
                mode,
            })
            .collect())
    }
}

/// Where a column's values are.
#[derive(Debug, Clone)]
pub enum Source {
    /// one after another from byte `offset` of region `region`
    Flat { region: u32, offset: u32 },
    /// the same value in every row
    Constant(i64),
    /// bit-packed groups, one for every 2048 rows from the batch's first (the storage's groups line up so)
    BitPacked(Vec<GroupAt>),
}

#[derive(Debug, Clone)]
pub struct Column {
    pub ty: Type,
    pub source: Source,
}

/// The year of the day `days` after 1970-01-01, and which day of it that is, from 0, as the kernels compute them: in 32
/// bits, which wrap for days far outside the years 1 to 9999. Years start in March here, so that the leap day is their
/// last: January and February are in the year before.
fn from_march(days: i64) -> (u32, u32) {
    let z = (days as u32).wrapping_add(719_468);
    let era = z / 146_097;
    let day = z - era * 146_097;
    let year = (day - day / 1460 + day / 36_524 - day / 146_096) / 365;
    let of_year = day - (365 * year + year / 4 - year / 100);
    (era * 400 + year, of_year)
}

/// The month of the day `days` after 1970-01-01, counted from January of the year 0.
pub fn month_of(days: i64) -> i64 {
    let (year, of_year) = from_march(days);
    i64::from(year * 12 + (5 * of_year + 2) / 153 + 2)
}

/// Which day of its month the day `days` after 1970-01-01 is, from 1.
pub fn day_of_month(days: i64) -> i64 {
    let (_, of_year) = from_march(days);
    i64::from(of_year - (153 * ((5 * of_year + 2) / 153) + 2) / 5 + 1)
}

/// Which day of its year, which starts in January, the day `days` after 1970-01-01 is, from 1.
pub fn day_of_year(days: i64) -> i64 {
    let (year, of_year) = from_march(days);
    // January and February are the last 59 or 60 days from March on
    let leap = year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400));
    i64::from(if of_year >= 306 {
        of_year - 305
    } else {
        of_year + 60 + u32::from(leap)
    })
}

/// A step of a program: it pops its operands and pushes its result. Comparisons push 0 or 1; `And`, `Or` and `Not`
/// take any value other than 0 as true.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Op {
    Column(u8),
    Constant(i64),
    Add,
    Sub,
    Mul,
    Neg,
    Lt,
    Le,
    Gt,
    Ge,
    Eq,
    Ne,
    And,
    Or,
    Not,
    /// divided by this number above 0, rounded down (only in a [`crate::scan::ScanQuery`])
    DivBy(i64),
    /// of three operands, the second where the last is not 0, else the first (only in a [`crate::scan::ScanQuery`])
    Select,
    /// of a day, counted from 1970-01-01, its month, counted from January of the year 0 ([`month_of`]); only in a
    /// [`crate::scan::ScanQuery`], and only right for the days the calendar's years 1 to 9999 have
    Month,
    /// of a day, as [`Op::Month`] takes it, which one of its month it is, from 1 ([`day_of_month`])
    DayOfMonth,
    /// of a day, as [`Op::Month`] takes it, which one of its year it is, from 1 ([`day_of_year`])
    DayOfYear,
    /// 1 where the operand is in the list at this place of [`crate::scan::ScanQuery::lists`], else 0 (only in one of those)
    In(u8),
}

impl Op {
    fn code(self) -> u32 {
        match self {
            Op::Column(c) => 1 | u32::from(c) << 8,
            Op::Constant(_) => 2,
            Op::Add => 3,
            Op::Sub => 4,
            Op::Mul => 5,
            Op::Neg => 6,
            Op::Lt => 7,
            Op::Le => 8,
            Op::Gt => 9,
            Op::Ge => 10,
            Op::Eq => 11,
            Op::Ne => 12,
            Op::And => 13,
            Op::Or => 14,
            Op::Not => 15,
            Op::DivBy(_) => 16,
            Op::Select => 17,
            Op::Month => 18,
            Op::DayOfMonth => 19,
            Op::DayOfYear => 20,
            Op::In(_) => 21,
        }
    }

    /// Operands it pops.
    fn pops(self) -> usize {
        match self {
            Op::Column(_) | Op::Constant(_) => 0,
            Op::Neg | Op::Not | Op::DivBy(_) | Op::Month | Op::DayOfMonth | Op::DayOfYear | Op::In(_) => 1,
            Op::Select => 3,
            _ => 2,
        }
    }
}

/// An expression of a row's columns.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct Program(pub Vec<Op>);

impl Program {
    /// Checks that it leaves one value on a stack no deeper than [`MAX_STACK`], is within the other limits and reads columns
    /// that exist.
    pub fn check(&self, columns: usize) -> Result<(), String> {
        if self.0.len() > MAX_OPS {
            return Err(format!("a program of {} ops", self.0.len()));
        }
        // of each value on the stack, how many ops are inside each other
        let mut nested: Vec<usize> = Vec::with_capacity(MAX_STACK);
        for op in &self.0 {
            if let Op::Column(c) = op
                && usize::from(*c) >= columns
            {
                return Err(format!("column {c} of {columns}"));
            }
            if let Op::DivBy(by) = op
                && *by <= 0
            {
                return Err(format!("a division by {by}"));
            }
            let operands = nested
                .len()
                .checked_sub(op.pops())
                .ok_or_else(|| format!("{op:?} has too few operands"))?;
            let of_operands = nested.drain(operands..).max();
            nested.push(of_operands.map_or(0, |n| n + 1));
            if nested.len() > MAX_STACK {
                return Err(format!("a stack deeper than {MAX_STACK}"));
            }
            if nested.last().is_some_and(|&n| n > MAX_NESTED) {
                return Err(format!("more than {MAX_NESTED} ops inside each other"));
            }
        }
        if nested.len() != 1 {
            return Err(format!("a program leaves {} values", nested.len()));
        }
        Ok(())
    }

    /// Its value on the CPU, from the row's column values. It has no [`Op::In`].
    pub fn eval(&self, row: &[i64]) -> i64 {
        self.eval_with(row, &[])
    }

    /// Its value on the CPU, from the row's column values and the query's sorted lists.
    pub fn eval_with(&self, row: &[i64], lists: &[Vec<i64>]) -> i64 {
        let mut stack: Vec<i64> = Vec::with_capacity(MAX_STACK);
        for op in &self.0 {
            let value = match *op {
                Op::Column(c) => row[usize::from(c)],
                Op::Constant(k) => k,
                Op::Neg => stack.pop().unwrap_or(0).wrapping_neg(),
                Op::Not => i64::from(stack.pop().unwrap_or(0) == 0),
                Op::DivBy(by) => stack.pop().unwrap_or(0).checked_div_euclid(by).unwrap_or(0),
                Op::Month => month_of(stack.pop().unwrap_or(0)),
                Op::DayOfMonth => day_of_month(stack.pop().unwrap_or(0)),
                Op::DayOfYear => day_of_year(stack.pop().unwrap_or(0)),
                Op::In(list) => {
                    let value = stack.pop().unwrap_or(0);
                    i64::from(
                        lists
                            .get(usize::from(list))
                            .is_some_and(|l| l.binary_search(&value).is_ok()),
                    )
                }
                Op::Select => {
                    let mut pop = || stack.pop().unwrap_or(0);
                    let (chosen, then, otherwise) = (pop(), pop(), pop());
                    if chosen != 0 { then } else { otherwise }
                }
                op => {
                    let b = stack.pop().unwrap_or(0);
                    let a = stack.pop().unwrap_or(0);
                    match op {
                        Op::Add => a.wrapping_add(b),
                        Op::Sub => a.wrapping_sub(b),
                        Op::Mul => a.wrapping_mul(b),
                        Op::Lt => i64::from(a < b),
                        Op::Le => i64::from(a <= b),
                        Op::Gt => i64::from(a > b),
                        Op::Ge => i64::from(a >= b),
                        Op::Eq => i64::from(a == b),
                        Op::Ne => i64::from(a != b),
                        Op::And => i64::from(a != 0 && b != 0),
                        Op::Or => i64::from(a != 0 || b != 0),
                        _ => unreachable!("the other ops are above"),
                    }
                }
            };
            stack.push(value);
        }
        stack.pop().unwrap_or(0)
    }

    fn encode(&self, words: &mut Vec<u32>) -> (u32, u32) {
        let start = words.len() as u32;
        for op in &self.0 {
            words.push(op.code());
            if let Op::Constant(k) = op {
                words.push(*k as u32);
                words.push((*k >> 32) as u32);
            }
        }
        (start, words.len() as u32 - start)
    }
}

/// An aggregate of the rows that pass the filter, per group.
#[derive(Debug, Clone)]
pub enum Aggregate {
    Sum(Program),
    Count,
}

/// A scan, filter and grouped sums over `rows` rows.
#[derive(Debug, Clone, Default)]
pub struct Query {
    pub rows: u32,
    pub columns: Vec<Column>,
    /// rows for which it is 0 are left out
    pub filter: Option<Program>,
    /// the group of a row, from 0 to `groups - 1`; without one, every row is in group 0
    pub key: Option<Program>,
    pub groups: u32,
    pub aggregates: Vec<Aggregate>,
}

/// A query as the kernels read it.
#[derive(Debug, Clone)]
pub struct Plan {
    pub words: Vec<u32>,
    /// groups times aggregates: the sums the result has
    pub slots: usize,
    pub workgroups: u32,
}

impl Plan {
    /// The most rows one workgroup adds up: its partial sums stay exact while this times the largest absolute value
    /// an aggregate adds stays below 2^63.
    pub fn rows_per_workgroup(&self) -> u64 {
        let rows = u64::from(self.words[0]);
        rows.div_ceil(u64::from(self.workgroups) * u64::from(THREADS)) * u64::from(THREADS)
    }
}

impl Query {
    /// The plan the kernels read; an error for a query they cannot run.
    pub fn plan(&self) -> Result<Plan, String> {
        let groups = if self.key.is_some() { self.groups } else { 1 };
        if groups == 0 || self.aggregates.is_empty() {
            return Err("a query has no groups or no aggregates".into());
        }
        let slots = groups as usize * self.aggregates.len();
        if slots > MAX_SHARED_SLOTS {
            return Err(format!(
                "{slots} sums are more than a workgroup keeps ({MAX_SHARED_SLOTS})"
            ));
        }
        if self.columns.len() > 255 {
            return Err("more than 255 columns".into());
        }
        let n = self.columns.len();
        for program in self
            .filter
            .iter()
            .chain(&self.key)
            .chain(self.aggregates.iter().filter_map(|a| match a {
                Aggregate::Sum(p) => Some(p),
                Aggregate::Count => None,
            }))
        {
            program.check(n)?;
        }
        let batch_groups = (self.rows as usize).div_ceil(GROUP_ROWS);
        for (i, column) in self.columns.iter().enumerate() {
            match &column.source {
                Source::Flat { region, offset } => {
                    if *region as usize >= MAX_REGIONS || !(*offset as usize).is_multiple_of(4) {
                        return Err(format!("column {i}: region {region}, offset {offset}"));
                    }
                }
                Source::Constant(_) => {}
                Source::BitPacked(at) => {
                    if at.len() < batch_groups {
                        return Err(format!("column {i}: {} groups for {} rows", at.len(), self.rows));
                    }
                    for g in at {
                        if g.region as usize >= MAX_REGIONS || !(g.offset as usize).is_multiple_of(4) {
                            return Err(format!("column {i}: a group in region {}, at {}", g.region, g.offset));
                        }
                        match g.mode {
                            MODE_CONSTANT | MODE_CONSTANT_DELTA | MODE_FOR => {}
                            MODE_DELTA_FOR => return Err(format!("column {i}: delta-FOR is not decoded on the GPU")),
                            mode => return Err(format!("column {i}: bit-packing mode {mode}")),
                        }
                    }
                }
            }
        }

        let mut words = vec![0u32; HEADER];
        words[0] = self.rows;
        words[1] = n as u32;
        words[2] = groups;
        words[3] = self.aggregates.len() as u32;
        words[8] = u32::from(slots > MAX_PRIVATE_SLOTS);
        words[9] = words.len() as u32;
        words.resize(words.len() + n * COLUMN_WORDS, 0);
        words[10] = words.len() as u32;
        words.resize(words.len() + 2 * self.aggregates.len(), 0);
        if let Some(filter) = &self.filter {
            (words[4], words[5]) = filter.encode(&mut words);
        }
        if let Some(key) = &self.key {
            (words[6], words[7]) = key.encode(&mut words);
        }
        for (a, aggregate) in self.aggregates.iter().enumerate() {
            let (start, len) = match aggregate {
                Aggregate::Sum(p) => p.encode(&mut words),
                Aggregate::Count => (0, 0),
            };
            let at = words[10] as usize + 2 * a;
            (words[at], words[at + 1]) = (start, len);
        }
        for (i, column) in self.columns.iter().enumerate() {
            let mut entry = [0u32; COLUMN_WORDS];
            entry[0] = u32::from(column.ty == Type::I64);
            match &column.source {
                Source::Flat { region, offset } => (entry[2], entry[3]) = (*region, *offset),
                Source::Constant(k) => {
                    entry[1] = 1;
                    (entry[5], entry[6]) = (*k as u32, (*k >> 32) as u32);
                }
                Source::BitPacked(at) => {
                    entry[1] = 2;
                    entry[4] = words.len() as u32;
                    entry[7] = at.len() as u32;
                    for g in at {
                        words.push(g.offset);
                        words.push(g.region | g.mode << 8);
                    }
                }
            }
            let at = HEADER + i * COLUMN_WORDS;
            words[at..at + COLUMN_WORDS].copy_from_slice(&entry);
        }
        let workgroups = self.rows.div_ceil(THREADS * ROWS_PER_THREAD).clamp(1, MAX_WORKGROUPS);
        Ok(Plan {
            words,
            slots,
            workgroups,
        })
    }

    /// The sums on the CPU, from the columns' values (`values[c][row]`), group by group, aggregates within a group:
    /// what the kernels must give.
    pub fn reference(&self, values: &[&[i64]]) -> Result<Vec<i128>, String> {
        let groups = if self.key.is_some() { self.groups } else { 1 } as usize;
        let mut sums = vec![0i128; groups * self.aggregates.len()];
        let mut row_values = vec![0i64; values.len()];
        for row in 0..self.rows as usize {
            for (v, column) in row_values.iter_mut().zip(values) {
                *v = column[row];
            }
            if let Some(filter) = &self.filter
                && filter.eval(&row_values) == 0
            {
                continue;
            }
            let group = match &self.key {
                Some(key) => {
                    let k = key.eval(&row_values);
                    usize::try_from(k)
                        .ok()
                        .filter(|&k| k < groups)
                        .ok_or_else(|| format!("row {row}: key {k} outside 0..{groups}"))?
                }
                None => 0,
            };
            for (a, aggregate) in self.aggregates.iter().enumerate() {
                let value = match aggregate {
                    Aggregate::Sum(p) => p.eval(&row_values),
                    Aggregate::Count => 1,
                };
                sums[group * self.aggregates.len() + a] += i128::from(value);
            }
        }
        Ok(sums)
    }
}

/// The sums the kernels wrote: the first word holds the error bits, the sums start at word 4, four words each.
pub fn read_results(words: &[u32], slots: usize) -> Result<Vec<i128>, String> {
    let errors = words.first().copied().ok_or("no results")?;
    if errors != 0 {
        let mut what = Vec::new();
        for (bit, text) in [
            (ERROR_KEY, "a group key outside the groups"),
            (ERROR_MODE, "a bit-packing mode it does not decode"),
            (ERROR_GROUP, "a row beyond its column's groups"),
            (ERROR_OP, "an unknown op"),
        ] {
            if errors & bit != 0 {
                what.push(text);
            }
        }
        return Err(format!("the kernel found {}", what.join(", ")));
    }
    Ok((0..slots)
        .map(|s| {
            let w = &words[4 + 4 * s..8 + 4 * s];
            let low = u64::from(w[0]) | u64::from(w[1]) << 32;
            let high = u64::from(w[2]) | u64::from(w[3]) << 32;
            (u128::from(low) | u128::from(high) << 64) as i128
        })
        .collect())
}

/// Words the results of `slots` sums take.
pub fn result_words(slots: usize) -> usize {
    4 + 4 * slots
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flat(region: u32) -> Column {
        Column {
            ty: Type::I32,
            source: Source::Flat { region, offset: 0 },
        }
    }

    #[test]
    fn programs_are_checked() {
        let ok = Program(vec![Op::Column(0), Op::Constant(3), Op::Lt]);
        assert!(ok.check(1).is_ok());
        assert!(ok.check(0).is_err(), "no column 0");
        assert!(Program(vec![Op::Add]).check(1).is_err());
        assert!(Program(vec![Op::Constant(1), Op::Constant(2)]).check(1).is_err());
        let deep = Program((0..=MAX_STACK).map(|_| Op::Constant(1)).collect());
        assert!(deep.check(1).is_err());
        let chain = |ops: usize| {
            let more = (0..ops).flat_map(|_| [Op::Constant(1), Op::Add]);
            Program([Op::Column(0)].into_iter().chain(more).collect())
        };
        assert!(chain(MAX_NESTED).check(1).is_ok());
        assert!(chain(MAX_NESTED + 1).check(1).is_err());
        let long = Program(
            [Op::Column(0)]
                .into_iter()
                .chain([Op::Neg; 2].repeat(MAX_OPS))
                .collect(),
        );
        assert!(long.check(1).is_err());
    }

    #[test]
    fn programs_wrap_and_compare_as_i64() {
        let p = Program(vec![Op::Column(0), Op::Constant(2), Op::Mul, Op::Column(1), Op::Sub]);
        assert_eq!(p.eval(&[i64::MAX, 3]), i64::MAX.wrapping_mul(2).wrapping_sub(3));
        let between = Program(vec![
            Op::Column(0),
            Op::Constant(-5),
            Op::Ge,
            Op::Column(0),
            Op::Constant(5),
            Op::Lt,
            Op::And,
            Op::Not,
        ]);
        assert_eq!(between.eval(&[-5, 0]), 0);
        assert_eq!(between.eval(&[5, 0]), 1);
    }

    #[test]
    fn plans_refuse_what_kernels_cannot_run() {
        let query = |columns, groups, aggregates: usize| Query {
            rows: 10,
            columns,
            key: Some(Program(vec![Op::Constant(0)])),
            groups,
            aggregates: vec![Aggregate::Count; aggregates],
            ..Default::default()
        };
        assert!(query(vec![flat(0)], 4, 4).plan().is_ok());
        assert!(query(vec![flat(0)], 1025, 1).plan().is_err(), "too many sums");
        assert!(query(vec![flat(4)], 1, 1).plan().is_err(), "no region 4");
        let delta_for = Column {
            ty: Type::I64,
            source: Source::BitPacked(vec![GroupAt {
                region: 0,
                offset: 8,
                mode: MODE_DELTA_FOR,
            }]),
        };
        assert!(query(vec![delta_for], 1, 1).plan().is_err(), "delta-FOR");
        let few = Column {
            ty: Type::I32,
            source: Source::BitPacked(vec![]),
        };
        assert!(query(vec![few], 1, 1).plan().is_err(), "no group for the rows");
    }

    #[test]
    fn results_read_as_i128() {
        let mut words = vec![0u32; result_words(2)];
        let (a, b) = (-3i128, i128::from(i64::MAX) * 5);
        for (s, v) in [a, b].into_iter().enumerate() {
            for (k, w) in (v as u128).to_le_bytes().chunks(4).enumerate() {
                words[4 + 4 * s + k] = u32::from_le_bytes([w[0], w[1], w[2], w[3]]);
            }
        }
        assert_eq!(read_results(&words, 2).unwrap(), vec![a, b]);
        words[0] = ERROR_KEY;
        assert!(read_results(&words, 2).is_err());
    }
}
