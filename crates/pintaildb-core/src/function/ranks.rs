//! The value at a place in the order of many numbers that lie in several lists, as the threads of an aggregate leave
//! them. A selection in place would need them in one list first, and then has one thread move them about. Here a sample
//! says between which two values the wanted one is, and one pass that only reads counts the values below those two and
//! copies the few between them; threads each take a part of it. C++ selects in one list (`QuantileOperation`); the
//! value at a place is the same, as those that order as equal are the same ([`KeptNumber::EXACT`]).

use super::kept::KeptNumber;
use pintaildb_common::Result;

/// A task, which gets its number.
pub(crate) type Task<'a> = dyn Fn(usize) -> Result<()> + Sync + 'a;

/// Runs a task for each number below the first argument, on threads or one after another, and returns when all are done
/// or one failed.
pub(crate) type Run<'a> = &'a dyn Fn(usize, &Task) -> Result<()>;

/// [`Run`] on this thread.
pub(crate) fn alone(parts: usize, task: &Task) -> Result<()> {
    (0..parts).try_for_each(task)
}

/// How many values the sample has.
const SAMPLED: usize = 8192;
/// How many values of the sample on each side of the wanted place lie between the two: about 4 standard deviations of
/// how far off the sample is at the median, where it is off the most.
const MARGIN: usize = 192;
/// How many values a task reads: about as many as a core's cache holds.
const PART: usize = 1 << 17;
/// How many values are compared at a time.
const BLOCK: usize = 1024;

/// The values of some lists, all of them around the places asked for last.
pub(crate) struct Ranks<'a, T> {
    lists: Vec<&'a [T]>,
    count: usize,
    run: Run<'a>,
    /// some of the values, in order
    sample: Vec<T>,
    around: Option<Around<T>>,
}

/// How the values lie around two of them. One that is missing is no bound.
struct Around<T> {
    low: Option<T>,
    high: Option<T>,
    below: usize,
    /// how many are the same as `low`, and as `high`
    lows: usize,
    highs: usize,
    between: Vec<T>,
}

impl<'a, T: KeptNumber + Send + Sync> Ranks<'a, T> {
    pub(crate) fn new(lists: Vec<&'a [T]>, run: Run<'a>) -> Self {
        Self {
            count: lists.iter().map(|list| list.len()).sum(),
            lists,
            run,
            sample: Vec::new(),
            around: None,
        }
    }

    /// The value at place `at` of all of them in order, which has to be one of their places.
    pub(crate) fn value(&mut self, at: usize) -> Result<T> {
        let mut margin = MARGIN;
        loop {
            if let Some(value) = self.around.as_mut().and_then(|around| around.value(at)) {
                return Ok(value);
            }
            self.around = Some(self.look_around(at, margin)?);
            // (once it reaches both ends of the sample, all values are between)
            margin *= 4;
        }
    }

    fn look_around(&mut self, at: usize, margin: usize) -> Result<Around<T>> {
        if self.sample.is_empty() {
            self.sample = self.sample();
        }
        let sampled = self.sample.len();
        let near = (at as u128 * sampled as u128 / self.count.max(1) as u128) as usize;
        let low = near.checked_sub(margin).map(|at| self.sample[at]);
        let high = self.sample.get(near + margin).copied();
        let parts: Vec<&[T]> = self.lists.iter().flat_map(|list| list.chunks(PART)).collect();
        let found: Vec<parking_lot::Mutex<Option<Around<T>>>> =
            parts.iter().map(|_| parking_lot::Mutex::new(None)).collect();
        (self.run)(parts.len(), &|part| {
            pintaildb_common::interrupt::check()?;
            *found[part].lock() = Some(Around::of(parts[part], low, high));
            Ok(())
        })?;
        let mut all = Around {
            low,
            high,
            below: 0,
            lows: 0,
            highs: 0,
            between: Vec::new(),
        };
        for part in found.into_iter().filter_map(parking_lot::Mutex::into_inner) {
            all.below += part.below;
            all.lows += part.lows;
            all.highs += part.highs;
            all.between.extend_from_slice(&part.between);
        }
        Ok(all)
    }

    /// Values from all over the lists, one from each of as many stretches of the same length, in order.
    fn sample(&self) -> Vec<T> {
        let stretch = self.count.div_ceil(SAMPLED).max(1);
        let mut sample = Vec::with_capacity(SAMPLED);
        // somewhere in its stretch, so that values which repeat at some distance don't all fall on one of them
        let mut random = 0x9E37_79B9_7F4A_7C15_u64;
        let mut start = 0;
        let mut next = 0;
        for list in &self.lists {
            while next < start + list.len() {
                sample.push(list[next - start]);
                random ^= random << 13;
                random ^= random >> 7;
                random ^= random << 17;
                let stretches = next / stretch + 1;
                next = stretches * stretch + (random % stretch as u64) as usize;
            }
            start += list.len();
        }
        sample.sort_unstable_by_key(|value| value.key());
        sample
    }
}

impl<T: KeptNumber> Around<T> {
    fn of(values: &[T], low: Option<T>, high: Option<T>) -> Self {
        let mut around = Self {
            low,
            high,
            below: 0,
            lows: 0,
            highs: 0,
            between: Vec::new(),
        };
        let (low, high) = (low.map(T::key), high.map(T::key));
        // (values that are both count once, as `low`)
        let same = low.is_some() && low == high;
        let mut kept = [T::default(); BLOCK];
        for block in values.chunks(BLOCK) {
            let mut len = 0;
            // (counted without a branch, as no one can tell on which side the next value is)
            for &value in block {
                let key = value.key();
                let above = low.is_none_or(|low| key > low);
                let under = high.is_none_or(|high| key < high);
                around.lows += usize::from(low.is_some_and(|low| key == low));
                around.below += usize::from(low.is_some_and(|low| key < low));
                around.highs += usize::from(!same & high.is_some_and(|high| key == high));
                kept[len] = value;
                len += usize::from(above & under);
            }
            around.between.extend_from_slice(&kept[..len]);
        }
        around
    }

    /// The value at place `at` of all, if it is known.
    fn value(&mut self, at: usize) -> Option<T> {
        let at = at.checked_sub(self.below)?;
        if at < self.lows {
            return self.low;
        }
        let at = at - self.lows;
        if at < self.between.len() {
            return Some(*self.between.select_nth_unstable_by_key(at, |value| value.key()).1);
        }
        if at - self.between.len() < self.highs {
            return self.high;
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The values at some places are those of all values in order, however they lie.
    fn check<T: KeptNumber + Send + Sync + std::fmt::Debug>(values: &[T], lists: usize) {
        let mut sorted = values.to_vec();
        sorted.sort_by(T::order);
        let lists: Vec<&[T]> = values.chunks(values.len().div_ceil(lists)).collect();
        let threads = |parts: usize, task: &Task| {
            std::thread::scope(|scope| {
                let started: Vec<_> = (0..parts).map(|part| scope.spawn(move || task(part))).collect();
                started.into_iter().try_for_each(|thread| thread.join().unwrap())
            })
        };
        let runs: [Run; 2] = [&alone, &threads];
        for run in runs {
            let mut ranks = Ranks::new(lists.clone(), run);
            let last = values.len() - 1;
            for at in [
                last / 2,
                last.div_ceil(2),
                0,
                last,
                last / 100,
                last / 1000 * 999,
                last / 2,
            ] {
                let bytes = |value: T| {
                    let mut bytes = Vec::new();
                    value.put(&mut bytes);
                    bytes
                };
                assert_eq!(
                    bytes(ranks.value(at).unwrap()),
                    bytes(sorted[at]),
                    "place {at} of {}",
                    values.len()
                );
            }
        }
    }

    #[test]
    fn places_are_those_of_a_sort() {
        const N: i64 = 300_000;
        let mixed = |i: i64| i.wrapping_mul(0x9E37_79B9_7F4A_7C15_u64 as i64) >> 20;
        check(&(0..N).map(mixed).collect::<Vec<_>>(), 5);
        check(&(0..N).collect::<Vec<_>>(), 1);
        check(&(0..N).rev().collect::<Vec<_>>(), 8);
        check(&(0..N).map(|i| i % 3).collect::<Vec<_>>(), 3);
        check(&[7_i64; 200_000], 2);
        // the sample sees none of the two values at the ends
        let mut few = vec![5_i64; N as usize];
        (few[12_345], few[200_001]) = (1, 9);
        check(&few, 4);
        for len in [1, 2, 3, 100] {
            check(&(0..len).map(mixed).collect::<Vec<_>>(), 1);
        }
        check(&(0..N).map(|i| (i % 200) as u8).collect::<Vec<_>>(), 3);
        check(&(0..N).map(|i| i128::from(mixed(i)) << 50).collect::<Vec<_>>(), 3);
        check(&(0..N).map(|i| i % 5 == 0).collect::<Vec<_>>(), 3);
    }

    #[test]
    fn floating_point_numbers_order_as_kept() {
        let odd = [0.0, -0.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY, 5e-324, -5e-324];
        let number = |i: i64| match i % 11 {
            at @ 0..7 => odd[at as usize],
            _ => (i.wrapping_mul(0x9E37_79B9_7F4A_7C15_u64 as i64) >> 30) as f64 / 1000.0,
        };
        let values: Vec<f64> = (0..200_000).map(number).collect();
        check(&values, 4);
        check(&values.iter().map(|&v| v as f32).collect::<Vec<_>>(), 4);
        let zeros: Vec<f64> = (0..100_000).map(|i| if i % 2 == 0 { 0.0 } else { -0.0 }).collect();
        check(&zeros, 2);
        for a in values.iter().take(40) {
            for b in values.iter().take(40) {
                assert_eq!(a.key().cmp(&b.key()), a.order(b), "{a} and {b}");
            }
        }
    }
}
