// Ported from cpp-baseline/src/include/pintaildb/common/types/hyperloglog.hpp, cpp-baseline/src/common/types/hyperloglog.cpp and
// cpp-baseline/extension/core_functions/aggregate/distributive/approx_count.cpp @ rust-port-baseline
//
//! `approx_count_distinct`'s sketch: `HyperLogLogP<10>`, with the estimator of Otmar Ertl's "New cardinality
//! estimation algorithms for HyperLogLog sketches" (arXiv:1702.01284).

/// The registers are indexed by the low `PRECISION` bits of a hash.
pub const PRECISION: usize = 10;
const Q: usize = 64 - PRECISION;
pub const M: usize = 1 << PRECISION;
const ALPHA: f64 = 0.721_347_520_444_481_7;

/// How many entries a sketch keeps in a list, of 2 bytes each, before it has all registers: a group of few rows takes less
/// than their [`M`] bytes.
const LISTED: usize = 256;
/// The bits of an entry of the list that hold the value of its register, which is [`HyperLogLog::MAX_REGISTER`] at most.
const VALUE_BITS: usize = 6;
const _: () = assert!(HyperLogLog::MAX_REGISTER < 1 << VALUE_BITS);

#[derive(Clone, Debug)]
pub struct HyperLogLog {
    registers: Registers,
}

#[derive(Clone, Debug)]
enum Registers {
    /// a register's index and what it holds at least ([`VALUE_BITS`]), in no order, for each value: fewer than [`LISTED`]
    Listed(Vec<u16>),
    All(Box<[u8; M]>),
}

impl Default for HyperLogLog {
    fn default() -> Self {
        Self {
            registers: Registers::Listed(Vec::new()),
        }
    }
}

impl HyperLogLog {
    /// Algorithm 1
    #[inline]
    pub fn insert(&mut self, hash: u64) {
        let (index, zeros) = Self::register(hash);
        self.raise(index, zeros);
    }

    /// [`Self::insert`] of each of `hashes`.
    pub fn insert_all(&mut self, hashes: impl IntoIterator<Item = u64>) {
        let mut hashes = hashes.into_iter();
        // (a sketch that has all registers needs no look at how it keeps them for each value)
        while !matches!(self.registers, Registers::All(_)) {
            let Some(hash) = hashes.next() else { return };
            self.insert(hash);
        }
        if let Registers::All(registers) = &mut self.registers {
            for hash in hashes {
                let (index, zeros) = Self::register(hash);
                registers[index] = registers[index].max(zeros);
            }
        }
    }

    /// Makes the register at `index` hold `value` at least.
    #[inline]
    fn raise(&mut self, index: usize, value: u8) {
        match &mut self.registers {
            Registers::All(registers) => registers[index] = registers[index].max(value),
            Registers::Listed(entries) => {
                entries.push((index << VALUE_BITS) as u16 | u16::from(value));
                if entries.len() >= LISTED {
                    self.registers = Registers::All(Box::new(self.registers()));
                }
            }
        }
    }

    /// What all registers hold.
    pub fn registers(&self) -> [u8; M] {
        match &self.registers {
            Registers::All(registers) => **registers,
            Registers::Listed(entries) => {
                let mut registers = [0; M];
                for &entry in entries {
                    let register = &mut registers[usize::from(entry >> VALUE_BITS)];
                    *register = (*register).max((entry & ((1 << VALUE_BITS) - 1)) as u8);
                }
                registers
            }
        }
    }

    /// A sketch with these registers, each [`Self::MAX_REGISTER`] at most.
    pub fn of_registers(registers: [u8; M]) -> Self {
        Self {
            registers: Registers::All(Box::new(registers)),
        }
    }

    /// The sketch as bytes, for [`Self::from_bytes`]: the entries of its list, or all registers.
    pub fn to_bytes(&self) -> Vec<u8> {
        match &self.registers {
            Registers::Listed(entries) => entries.iter().flat_map(|entry| entry.to_le_bytes()).collect(),
            Registers::All(registers) => registers.to_vec(),
        }
    }

    /// `None` for bytes that [`Self::to_bytes`] can't have written.
    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        if let Ok(registers) = <[u8; M]>::try_from(bytes) {
            let valid = registers.iter().all(|&register| register <= Self::MAX_REGISTER);
            return valid.then(|| Self::of_registers(registers));
        }
        let (entries, rest) = bytes.as_chunks::<2>();
        if !rest.is_empty() || entries.len() >= LISTED {
            return None;
        }
        let entries: Vec<u16> = entries.iter().map(|&entry| u16::from_le_bytes(entry)).collect();
        let limit = u16::from(Self::MAX_REGISTER);
        let valid = entries.iter().all(|entry| entry & ((1 << VALUE_BITS) - 1) <= limit);
        valid.then_some(Self {
            registers: Registers::Listed(entries),
        })
    }

    /// The register a hash goes to, and what that then holds at least.
    pub fn register(hash: u64) -> (usize, u8) {
        let rest = (hash >> PRECISION) | (1u64 << Q);
        (
            (hash & ((1 << PRECISION) - 1)) as usize,
            rest.trailing_zeros() as u8 + 1,
        )
    }

    /// Algorithm 2
    pub fn merge(&mut self, other: &HyperLogLog) {
        match &other.registers {
            Registers::Listed(entries) => {
                for &entry in entries {
                    self.raise(
                        usize::from(entry >> VALUE_BITS),
                        (entry & ((1 << VALUE_BITS) - 1)) as u8,
                    );
                }
            }
            Registers::All(others) => self.merge_registers(others),
        }
    }

    /// [`Self::merge`] of a sketch with these registers, each [`Self::MAX_REGISTER`] at most.
    pub fn merge_registers(&mut self, others: &[u8; M]) {
        if let Registers::Listed(_) = self.registers {
            self.registers = Registers::All(Box::new(self.registers()));
        }
        if let Registers::All(registers) = &mut self.registers {
            for (register, other) in registers.iter_mut().zip(others.iter()) {
                *register = (*register).max(*other);
            }
        }
    }

    /// Algorithms 4 and 6
    pub fn count(&self) -> i64 {
        match &self.registers {
            Registers::Listed(entries) if entries.is_empty() => 0,
            _ => Self::count_of(&self.registers()),
        }
    }

    /// [`Self::count`] of a sketch with these `registers`.
    pub fn count_of(registers: &[u8]) -> i64 {
        let mut c = [0u32; Q + 2];
        for &register in registers {
            c[register as usize] += 1;
        }
        let m = M as f64;
        let mut z = m * tau((m - f64::from(c[Q])) / m);
        for k in (1..=Q).rev() {
            z += f64::from(c[k]);
            z *= 0.5;
        }
        z += m * sigma(f64::from(c[0]) / m);
        (ALPHA * m * m / z).round() as i64
    }

    /// The highest value a register can hold: the position of the first set bit of a hash.
    pub const MAX_REGISTER: u8 = (Q + 1) as u8;
}

/// `HyperLogLogBase::HLLSigma`, taken from Redis
fn sigma(mut x: f64) -> f64 {
    if x == 1.0 {
        return f64::INFINITY;
    }
    let (mut y, mut z) = (1.0, x);
    loop {
        x *= x;
        let previous = z;
        z += x * y;
        y += y;
        if previous == z {
            return z;
        }
    }
}

/// `HyperLogLogBase::HLLTau`, taken from Redis
fn tau(mut x: f64) -> f64 {
    if x == 0.0 || x == 1.0 {
        return 0.0;
    }
    let (mut y, mut z) = (1.0, 1.0 - x);
    loop {
        x = x.sqrt();
        let previous = z;
        y *= 0.5;
        z -= (1.0 - x).powi(2) * y;
        if previous == z {
            return z / 3.0;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pintaildb_common::hash::murmur64;

    /// The registers and the estimate of sketches of `values`, kept as a list or not, are those of all registers from
    /// the start, also merged from parts and read back from bytes.
    #[test]
    fn a_list_of_entries_is_the_same_sketch() {
        for (values, different) in [
            (0u64, 1u64),
            (1, 1),
            (200, 200),
            (255, 7),
            (256, 7),
            (257, 300),
            (5000, 5000),
        ] {
            let hashes: Vec<u64> = (0..values).map(|value| murmur64(value % different)).collect();
            let mut expected = [0u8; M];
            for &hash in &hashes {
                let (index, value) = HyperLogLog::register(hash);
                expected[index] = expected[index].max(value);
            }
            let mut single = HyperLogLog::default();
            hashes.iter().for_each(|&hash| single.insert(hash));
            let mut all = HyperLogLog::default();
            all.insert_all(hashes.iter().copied());
            for sketch in [&single, &all] {
                assert_eq!(sketch.registers(), expected);
                assert_eq!(sketch.count(), HyperLogLog::count_of(&expected));
                let read = HyperLogLog::from_bytes(&sketch.to_bytes()).unwrap();
                assert_eq!(read.registers(), expected);
            }
            for at in [0, hashes.len() / 10, hashes.len() / 2, hashes.len()] {
                let mut parts = [HyperLogLog::default(), HyperLogLog::default()];
                parts[0].insert_all(hashes[..at].iter().copied());
                parts[1].insert_all(hashes[at..].iter().copied());
                let [mut first, second] = parts;
                first.merge(&second);
                assert_eq!(first.registers(), expected, "{values} values, split at {at}");
            }
        }
    }

    #[test]
    fn bytes_that_are_no_sketch() {
        assert!(HyperLogLog::from_bytes(&[1]).is_none());
        assert!(HyperLogLog::from_bytes(&[0xff, 0xff]).is_none());
        assert!(HyperLogLog::from_bytes(&[0; 2 * LISTED]).is_none());
        assert!(HyperLogLog::from_bytes(&[HyperLogLog::MAX_REGISTER + 1; M]).is_none());
    }
}
