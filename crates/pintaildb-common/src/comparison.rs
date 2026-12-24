// Ported from cpp-baseline/src/include/pintaildb/common/operator/comparison_operators.hpp @ rust-port-baseline

use crate::types::Interval;
use std::cmp::Ordering;

/// The C++ baseline's total order on stored values (`Equals` / `GreaterThan` and friends). It differs
/// from Rust's `PartialOrd` only for floats: NaN equals NaN and is greater than every other
/// value, and `-0.0 == 0.0`. Intervals compare in normalized form.
pub trait DuckOrd: Copy {
    fn duck_cmp(&self, other: &Self) -> Ordering;

    #[inline]
    fn duck_eq(&self, other: &Self) -> bool {
        self.duck_cmp(other) == Ordering::Equal
    }

    /// The positions of the first smallest and the first largest of `values`, which are not empty.
    #[inline]
    fn first_extremes(values: &[Self]) -> (usize, usize) {
        let (mut min, mut max) = ((0, values[0]), (0, values[0]));
        for (index, value) in values.iter().enumerate().skip(1) {
            if value.duck_cmp(&min.1) == Ordering::Less {
                min = (index, *value);
            } else if value.duck_cmp(&max.1) == Ordering::Greater {
                max = (index, *value);
            }
        }
        (min.0, max.0)
    }

    /// The smallest (`least`) or the largest of `values`, which are not empty: the first of equal ones.
    #[inline]
    fn extreme(values: &[Self], least: bool) -> Self {
        let (smallest, largest) = Self::first_extremes(values);
        values[if least { smallest } else { largest }]
    }
}

macro_rules! ord_via_ord {
    ($($t:ty),*) => {$(
        impl DuckOrd for $t {
            #[inline]
            fn duck_cmp(&self, other: &Self) -> Ordering {
                self.cmp(other)
            }
            #[inline]
            fn duck_eq(&self, other: &Self) -> bool {
                self == other
            }
            /// The bounds first, by selects the compiler can vectorize, then where each first is.
            #[inline]
            fn first_extremes(values: &[Self]) -> (usize, usize) {
                let (mut min, mut max) = (values[0], values[0]);
                for &value in &values[1..] {
                    min = Ord::min(min, value);
                    max = Ord::max(max, value);
                }
                let at = |bound: Self| values.iter().position(|v| v.cmp(&bound) == Ordering::Equal).unwrap_or(0);
                (at(min), at(max))
            }
            /// By selects of one kind in each loop, which the compiler can vectorize.
            #[inline]
            fn extreme(values: &[Self], least: bool) -> Self {
                if least {
                    values[1..].iter().fold(values[0], |best, &value| Ord::min(best, value))
                } else {
                    values[1..].iter().fold(values[0], |best, &value| Ord::max(best, value))
                }
            }
        }
    )*};
}
ord_via_ord!(bool, i8, i16, i32, i64, i128, u8, u16, u32, u64, u128, Interval);

macro_rules! ord_float {
    ($($t:ty),*) => {$(
        impl DuckOrd for $t {
            #[inline]
            fn duck_cmp(&self, other: &Self) -> Ordering {
                match (self.is_nan(), other.is_nan()) {
                    (true, true) => Ordering::Equal,
                    (true, false) => Ordering::Greater,
                    (false, true) => Ordering::Less,
                    _ => self.partial_cmp(other).expect("non-NaN floats are ordered"),
                }
            }
            #[inline]
            fn duck_eq(&self, other: &Self) -> bool {
                self == other || (self.is_nan() && other.is_nan())
            }
            /// The bounds by plain comparisons in lanes the compiler can vectorize, which never pick a NaN, and
            /// NaNs (above every number) looked for apart; -0 and 0 are equal, the first of either taken.
            #[inline]
            #[allow(clippy::eq_op, reason = "x != x only for NaN")]
            fn first_extremes(values: &[Self]) -> (usize, usize) {
                const LANES: usize = 8;
                let (mut low, mut high) = ([<$t>::INFINITY; LANES], [<$t>::NEG_INFINITY; LANES]);
                let mut nan = false;
                let lanes = values.chunks_exact(LANES);
                let rest = lanes.remainder();
                for lane in lanes {
                    for j in 0..LANES {
                        let value = lane[j];
                        nan |= value != value;
                        low[j] = if value < low[j] { value } else { low[j] };
                        high[j] = if value > high[j] { value } else { high[j] };
                    }
                }
                let (mut least, mut most) = (<$t>::INFINITY, <$t>::NEG_INFINITY);
                for &value in low.iter().chain(rest) {
                    least = if value < least { value } else { least };
                }
                for &value in high.iter().chain(rest) {
                    most = if value > most { value } else { most };
                }
                nan |= rest.iter().any(|&v| v != v);
                let first_nan = if nan { values.iter().position(|&v| v != v) } else { None };
                let smallest = values.iter().position(|&v| v == least).or(first_nan).unwrap_or(0);
                let largest = first_nan.or_else(|| values.iter().position(|&v| v == most)).unwrap_or(0);
                (smallest, largest)
            }
        }
    )*};
}
ord_float!(f32, f64);

/// A comparison between two values, including the NULL-aware `DISTINCT FROM` forms
/// (the comparison `ExpressionType`s).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ComparisonType {
    Equal,
    NotEqual,
    LessThan,
    LessThanOrEqual,
    GreaterThan,
    GreaterThanOrEqual,
    DistinctFrom,
    NotDistinctFrom,
}

impl ComparisonType {
    /// Evaluates the comparison given each side's NULL flag and, when both are non-NULL, their
    /// ordering (`ComparisonOperationWrapper`). Ordinary comparisons are never true for NULLs.
    #[inline]
    pub fn evaluate(self, left_null: bool, right_null: bool, ordering: impl FnOnce() -> Ordering) -> bool {
        match self {
            Self::DistinctFrom if left_null || right_null => left_null != right_null,
            Self::NotDistinctFrom if left_null || right_null => left_null == right_null,
            _ if left_null || right_null => false,
            _ => {
                let o = ordering();
                match self {
                    Self::Equal | Self::NotDistinctFrom => o == Ordering::Equal,
                    Self::NotEqual | Self::DistinctFrom => o != Ordering::Equal,
                    Self::LessThan => o == Ordering::Less,
                    Self::LessThanOrEqual => o != Ordering::Greater,
                    Self::GreaterThan => o == Ordering::Greater,
                    Self::GreaterThanOrEqual => o != Ordering::Less,
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn float_order() {
        assert!(f64::NAN.duck_eq(&f64::NAN));
        assert_eq!(f64::NAN.duck_cmp(&f64::INFINITY), Ordering::Greater);
        assert!((-0.0f64).duck_eq(&0.0));
        assert_eq!(1.0f32.duck_cmp(&2.0), Ordering::Less);
    }

    #[test]
    fn extremes_of_values() {
        let numbers: Vec<i32> = (0..100).map(|i| (i * 37 + 11) % 101 - 50).collect();
        for count in [1, 2, 7, 8, 9, 100] {
            let values = &numbers[..count];
            assert_eq!(Some(i32::extreme(values, true)), values.iter().copied().min());
            assert_eq!(Some(i32::extreme(values, false)), values.iter().copied().max());
        }
        let floats = [2.5, -1.0, f64::NAN, 7.0];
        assert_eq!(f64::extreme(&floats, true), -1.0);
        assert!(f64::extreme(&floats, false).is_nan());
        assert_eq!(f64::extreme(&floats[..2], false), 2.5);
        // of equal ones the first
        assert!(f64::extreme(&[-0.0, 0.0], false).is_sign_negative());
        assert!(f64::extreme(&[0.0, -0.0], true).is_sign_positive());
    }

    #[test]
    fn null_semantics() {
        let eq = || Ordering::Equal;
        assert!(!ComparisonType::Equal.evaluate(true, true, eq));
        assert!(ComparisonType::NotDistinctFrom.evaluate(true, true, eq));
        assert!(!ComparisonType::NotDistinctFrom.evaluate(true, false, eq));
        assert!(ComparisonType::DistinctFrom.evaluate(false, true, eq));
        assert!(!ComparisonType::DistinctFrom.evaluate(false, false, eq));
        assert!(ComparisonType::GreaterThanOrEqual.evaluate(false, false, eq));
    }
}
