//! Exact arithmetic on the sums: numbers of as many bits as a product of two sums of DOUBLEs can have, rounded once at
//! the end.

use pintaildb_core::function::ExactSum;

/// The bits of a digit.
const BITS: i32 = 32;
/// What the lowest digit counts: 2^LOWEST, below the lowest bit of a product of two sums.
const LOWEST: i32 = -2304;
const DIGITS: usize = 160;

/// A sum that is exact: digits of 32 bits with room for carries, which wait until the end.
pub struct Wide {
    digits: [i64; DIGITS],
}

/// `mantissa * 2^exponent`, with a mantissa of 0 or a size from 0.5 to below 1: a DOUBLE that can't be too large.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Scaled {
    pub mantissa: f64,
    pub exponent: i32,
}

impl Wide {
    pub fn new() -> Self {
        Self { digits: [0; DIGITS] }
    }

    /// Adds `value * 2^exponent`.
    pub fn add(&mut self, value: i128, exponent: i32) {
        if value == 0 {
            return;
        }
        let sign = if value < 0 { -1 } else { 1 };
        let mut left = value.unsigned_abs();
        let place = exponent - LOWEST;
        let shift = place.rem_euclid(BITS);
        let mut at = place.div_euclid(BITS) as usize;
        while left != 0 {
            let part = u64::from(left as u32) << shift;
            self.digits[at] += sign * i64::from(part as u32);
            self.digits[at + 1] += sign * (part >> BITS) as i64;
            left >>= BITS;
            at += 1;
        }
    }

    /// Adds `sum * times`, for `times` below 2^48.
    pub fn add_sum(&mut self, sum: &Parts, times: i64) {
        for (i, &total) in sum.totals.iter().enumerate() {
            self.add(total * i128::from(times), sum.exponent + BITS * i as i32);
        }
    }

    /// Adds `sign * a * b`.
    pub fn add_product(&mut self, a: &Parts, b: &Parts, sign: i128) {
        for (i, &x) in a.totals.iter().enumerate() {
            for (j, &y) in b.totals.iter().enumerate() {
                let exponent = a.exponent + b.exponent + BITS * (i + j) as i32;
                // (78 bits by 32, and by 46)
                self.add(sign * x * (y & 0xffff_ffff), exponent);
                self.add(sign * x * (y >> BITS), exponent + BITS);
            }
        }
    }

    /// The number, rounded to the nearest with 53 bits.
    pub fn value(mut self) -> Scaled {
        let negative = self.carry() < 0;
        if negative {
            self.digits.iter_mut().for_each(|digit| *digit = -*digit);
            self.carry();
        }
        let Some(top) = self.digits.iter().rposition(|&digit| digit != 0) else {
            return Scaled::ZERO;
        };
        let mut bits = 0u128;
        for i in 0..4 {
            bits = bits << BITS | top.checked_sub(i).map_or(0, |at| self.digits[at] as u128);
        }
        // what is below decides between two DOUBLEs only where the rest is half way
        if self.digits[..top.saturating_sub(3)].iter().any(|&digit| digit != 0) {
            bits |= 1;
        }
        let value = Scaled::new(bits as f64, LOWEST + BITS * (top as i32 - 3));
        if negative { value.negated() } else { value }
    }

    /// Takes each digit into 0 to 2^32 - 1; what is left above the highest, -1 for a negative number.
    fn carry(&mut self) -> i64 {
        let mut carry = 0;
        for digit in &mut self.digits {
            let sum = *digit + carry;
            *digit = sum & 0xffff_ffff;
            carry = sum >> BITS;
        }
        carry
    }
}

impl Scaled {
    pub const ZERO: Self = Self {
        mantissa: 0.0,
        exponent: 0,
    };

    /// `value * 2^exponent`, of a finite value.
    pub fn new(value: f64, exponent: i32) -> Self {
        if value == 0.0 {
            return Self::ZERO;
        }
        // (a subnormal one is made normal first)
        let (value, exponent) = match value.abs() < f64::MIN_POSITIVE {
            true => (value * power(64), exponent - 64),
            false => (value, exponent),
        };
        let bits = value.to_bits();
        let own = (bits >> 52 & 0x7ff) as i32 - 1022;
        Self {
            mantissa: f64::from_bits(bits & !(0x7ff << 52) | 1022 << 52),
            exponent: exponent + own,
        }
    }

    fn negated(self) -> Self {
        Self {
            mantissa: -self.mantissa,
            ..self
        }
    }

    /// The number times 2^`exponent`, as a DOUBLE: infinite if it is too large for one.
    pub fn times_power(self, exponent: i32) -> f64 {
        let exponent = (self.exponent + exponent).clamp(-2200, 2200);
        // in steps that are DOUBLEs themselves
        let third = exponent / 3;
        self.mantissa * power(third) * power(third) * power(exponent - 2 * third)
    }

    pub fn value(self) -> f64 {
        self.times_power(0)
    }
}

/// 2^`exponent`, for a normal DOUBLE.
fn power(exponent: i32) -> f64 {
    f64::from_bits(((exponent + 1023) as u64) << 52)
}

/// A sum of DOUBLEs, or a DOUBLE, that is not rounded: the sum of `totals[i] * 2^(exponent + 32 * i)`.
#[derive(Debug, Clone, Copy)]
pub struct Parts {
    totals: [i128; 3],
    exponent: i32,
}

impl Parts {
    /// `None` if some values of the sum weren't finite.
    pub fn of_sum(sum: &ExactSum) -> Option<Self> {
        let (totals, exponent) = sum.to_parts()?;
        // (a sum of zeros has a place below all others)
        let exponent = if totals == [0; 3] { 0 } else { exponent };
        Some(Self { totals, exponent })
    }

    pub fn of_value(value: Scaled) -> Self {
        Self {
            totals: [(value.mantissa * power(53)) as i128, 0, 0],
            exponent: value.exponent - 53,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sum(values: &[f64]) -> Parts {
        let mut sum = ExactSum::default();
        sum.add_all(values);
        Parts::of_sum(&sum).unwrap()
    }

    #[test]
    fn sums_come_back() {
        for value in [1.0, -1.0, 0.1, -3.7e300, 5e-324, -2.5e-310, f64::MAX, 1e16 + 2.0] {
            let mut wide = Wide::new();
            wide.add_sum(&sum(&[value]), 1);
            assert_eq!(wide.value().value(), value);
            let mut wide = Wide::new();
            wide.add_sum(&Parts::of_value(Scaled::new(value, 0)), 1);
            assert_eq!(wide.value().value(), value);
        }
        assert_eq!(Wide::new().value(), Scaled::ZERO);
    }

    #[test]
    fn small_differences_of_large_products_are_exact() {
        // (2^40 + 1)^2 - 2^80 - 2^41 = 1
        let (a, one) = (sum(&[2f64.powi(40) + 1.0]), sum(&[1.0]));
        let mut wide = Wide::new();
        wide.add_product(&a, &a, 1);
        wide.add_product(&sum(&[2f64.powi(40)]), &sum(&[2f64.powi(40)]), -1);
        wide.add_product(&sum(&[2f64.powi(41)]), &one, -1);
        assert_eq!(wide.value().value(), 1.0);
        // and past what a DOUBLE holds
        let large = sum(&[1e300]);
        let mut wide = Wide::new();
        wide.add_product(&large, &large, -1);
        let value = wide.value();
        assert_eq!(value.value(), f64::NEG_INFINITY);
        let expected = 1e300f64.log2() * 2.0;
        assert!(((-value.mantissa).log2() + f64::from(value.exponent) - expected).abs() < 1e-9);
    }

    #[test]
    fn halves_round_to_even() {
        for (low, expected) in [(0.0, 0.0), (2f64.powi(-200), 2.0), (-(2f64.powi(-200)), 0.0)] {
            let mut wide = Wide::new();
            wide.add_sum(&sum(&[2f64.powi(53)]), 1);
            wide.add_sum(&sum(&[1.0]), 1);
            wide.add_sum(&sum(&[low]), 1);
            assert_eq!(wide.value().value(), 2f64.powi(53) + expected);
        }
    }
}
