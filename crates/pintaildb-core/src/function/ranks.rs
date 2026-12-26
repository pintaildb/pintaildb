//! The value at a place in the order of many numbers that lie in several lists, as the threads of an aggregate leave
//! them. A selection in place would need them in one list first, and then has one thread move them about. Here a sample
//! says between which two values the wanted one is, and one pass that only reads counts the values below those two and
//! copies the few between them; threads each take a part of it. C++ selects in one list (`QuantileOperation`); the
//! value at a place is the same, as those that order as equal are the same ([`KeptNumber::EXACT`]).
//!
//! For several places, one pass does that around all of them at once ([`Ranks::look_for`]).

use std::cmp::Reverse;

use super::kept::KeptNumber;
use pintaildb_common::Result;

/// A task, which gets its number.
pub(crate) type Task<'a> = dyn Fn(usize) -> Result<()> + Sync + 'a;

/// What a search gets from the operator it is for.
pub(crate) trait Help {
    /// Runs a task for each number below `parts`, on threads or one after another, and returns when all are done or one
    /// failed.
    fn run(&self, parts: usize, task: &Task) -> Result<()>;

    /// Room for so many bytes within the memory limit, or the out-of-memory error.
    fn room(&self, bytes: usize) -> Result<Room>;

    /// How many threads run the tasks.
    fn threads(&self) -> usize {
        1
    }
}

/// Memory that is given back when this is dropped.
pub(crate) type Room = Box<dyn std::any::Any>;

/// A function that runs the tasks, where nobody counts the memory.
impl<F: Fn(usize, &Task) -> Result<()>> Help for F {
    fn run(&self, parts: usize, task: &Task) -> Result<()> {
        self(parts, task)
    }

    fn room(&self, _bytes: usize) -> Result<Room> {
        Ok(Box::new(()))
    }
}

pub(crate) type Run<'a> = &'a dyn Help;

/// [`Run`] on this thread.
pub(crate) fn alone(parts: usize, task: &Task) -> Result<()> {
    (0..parts).try_for_each(task)
}

/// How many values the sample has.
const SAMPLED: usize = 8192;
/// How many values of the sample on each side of the wanted place lie between the two: about 4 standard deviations of
/// how far off the sample is at the median, where it is off the most.
const MARGIN: usize = 192;
/// The least of them, where there is little room for the values between the two. The search may take some passes then.
const LEAST_MARGIN: usize = 12;
/// How many values a task reads: about as many as a core's cache holds.
const PART: usize = 1 << 17;
/// How many values are compared at a time.
const BLOCK: usize = 1024;
/// A pass for several places copies about this part of the values at most; more places take more passes.
const COPIED: usize = 4;
/// What a pass holds for each value it copies: twice its size while the lists of the copies grow, then once more where
/// those of the threads come together.
const HELD: usize = 3;
/// Of how many places from one stretch of values on it is sorted, rather than each of them looked for.
const SORTED_PLACES: usize = 4;

/// Whether `places`, in order, of `count` values lie so that the passes for them copy nearly all of the values, as those
/// of more than some 20 quantiles do. One thread is faster then to put the values in order: with 5 million of them the
/// search takes as long as that for 25 to 30 quantiles, and 1.7 times as long for 101.
pub(crate) fn are_all_over(places: &[usize], count: usize) -> bool {
    // (in values rather than those of the sample)
    let margin = (MARGIN as u128 * count as u128 / SAMPLED as u128) as usize;
    let (mut copied, mut end) = (0, 0);
    for &at in places {
        let (low, high) = (at.saturating_sub(margin).max(end), (at + margin).min(count));
        copied += high.saturating_sub(low);
        end = high;
    }
    copied > count / 20 * 19
}

/// The values of some lists, all of them around the places asked for last.
pub(crate) struct Ranks<'a, T> {
    lists: Vec<&'a [T]>,
    count: usize,
    run: Run<'a>,
    /// some of the values, in order
    sample: Vec<T>,
    /// with the room its values take
    around: Option<(Around<T>, Room)>,
    /// the values [`Self::look_for`] found, by their places
    found: Vec<(usize, T)>,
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
            found: Vec::new(),
        }
    }

    /// Looks for the values at `places`, which are in order and each there once, together: [`Self::value`] knows them
    /// then, but for some that the sample was too far off for, which it looks for itself.
    pub(crate) fn look_for(&mut self, places: &[usize]) -> Result<()> {
        // one list in order needs no search, and one that is not shows it soon
        if let [list] = self.lists[..] {
            let (up, down) = (
                list.is_sorted_by_key(|v| v.key()),
                list.is_sorted_by_key(|v| Reverse(v.key())),
            );
            if up || down {
                let value = |at: usize| list[if up { at } else { list.len() - 1 - at }];
                self.found = places.iter().map(|&at| (at, value(at))).collect();
                return Ok(());
            }
        }
        if self.sample.is_empty() {
            self.sample = self.sample();
        }
        let sampled = self.sample.len();
        let least = 2 * MARGIN;
        let mut most = (sampled / COPIED).max(least).min(places.len().saturating_mul(least));
        // smaller passes where the memory limit leaves no room for that. Where it leaves none for the smallest,
        // `value` looks for each place on its own, which takes less
        let _room = loop {
            match self.run.room(self.copies(most)) {
                Ok(room) => break room,
                Err(_) if most <= least => return Ok(()),
                Err(_) => most = (most / 2).max(least),
            }
        };
        // the stretches of the sample the places are in, those of a pass at a time
        let (mut stretches, mut first): (Vec<(usize, usize)>, usize) = (Vec::new(), 0);
        for (i, &at) in places.iter().enumerate() {
            let near = (at as u128 * sampled as u128 / self.count.max(1) as u128) as usize;
            // (past the end of the sample there is no bound)
            let (low, high) = (near.saturating_sub(MARGIN), (near + MARGIN).min(sampled));
            let copied: usize = stretches.iter().map(|(low, high)| high - low).sum();
            let more = high - stretches.last().map_or(low, |&(_, end)| low.max(end).min(high));
            if copied + more > most && !stretches.is_empty() {
                self.look_in(&stretches, &places[first..i])?;
                stretches.clear();
                first = i;
            }
            match stretches.last_mut() {
                Some((_, end)) if low <= *end => *end = high,
                _ => stretches.push((low, high)),
            }
        }
        if !stretches.is_empty() {
            self.look_in(&stretches, &places[first..])?;
        }
        Ok(())
    }

    /// One pass of [`Self::look_for`], for places in these stretches of the sample.
    fn look_in(&mut self, stretches: &[(usize, usize)], places: &[usize]) -> Result<()> {
        // the ends of the stretches, and cuts in long ones
        let is_bound = |&at: &usize| at > 0 && at < self.sample.len();
        let mut bounds: Vec<T> = Vec::new();
        for &(low, high) in stretches {
            let cuts = (low..high).step_by(2 * MARGIN).chain([high]);
            bounds.extend(cuts.filter(is_bound).map(|at| self.sample[at]));
        }
        bounds.dedup_by_key(|bound| bound.key());
        let cuts = Cuts {
            keys: bounds.iter().map(|bound| bound.key()).collect(),
        };
        let mut copied = vec![false; 2 * bounds.len() + 1];
        for &(low, high) in stretches {
            let from = if is_bound(&low) {
                cuts.gap(self.sample[low].key())
            } else {
                0
            };
            let to = if is_bound(&high) {
                cuts.gap(self.sample[high].key())
            } else {
                2 * bounds.len()
            };
            (from..=to)
                .filter(|gap| gap % 2 == 0)
                .for_each(|gap| copied[gap] = true);
        }
        let parts: Vec<&[T]> = self.lists.iter().flat_map(|list| list.chunks(PART)).collect();
        let found: Vec<parking_lot::Mutex<Option<Gaps<T>>>> =
            parts.iter().map(|_| parking_lot::Mutex::new(None)).collect();
        self.run.run(parts.len(), &|part| {
            pintaildb_common::interrupt::check()?;
            *found[part].lock() = Some(Gaps::of(parts[part], &cuts, &copied));
            Ok(())
        })?;
        let mut found: Vec<Gaps<T>> = found.into_iter().filter_map(parking_lot::Mutex::into_inner).collect();
        // each place is in the gap up to whose end there are more values than it
        let mut wanted: Vec<Wanted<T>> = Vec::new();
        let (mut before, mut next) = (0, 0);
        for gap in 0..copied.len() {
            let start = before;
            before += found.iter().map(|part| part.counts[gap]).sum::<usize>();
            let from = next;
            next += places[from..].partition_point(|&at| at < before);
            if next == from {
                continue;
            }
            let inside = &places[from..next];
            if gap % 2 == 1 {
                self.found.extend(inside.iter().map(|&at| (at, bounds[gap / 2])));
            } else if copied[gap] {
                let pieces = found.iter_mut().map(|part| std::mem::take(&mut part.values[gap / 2]));
                wanted.push(Wanted {
                    start,
                    places: inside,
                    pieces: parking_lot::Mutex::new(pieces.collect()),
                });
            }
        }
        let values = parking_lot::Mutex::new(Vec::with_capacity(places.len()));
        self.run.run(wanted.len(), &|at| {
            let found = wanted[at].find();
            values.lock().extend(found);
            Ok(())
        })?;
        self.found.append(&mut values.into_inner());
        self.found.sort_unstable_by_key(|&(at, _)| at);
        Ok(())
    }

    /// The value at place `at` of all of them in order, which has to be one of their places.
    pub(crate) fn value(&mut self, at: usize) -> Result<T> {
        if let Ok(found) = self.found.binary_search_by_key(&at, |&(at, _)| at) {
            return Ok(self.found[found].1);
        }
        if let Some(value) = self.around.as_mut().and_then(|(around, _)| around.value(at)) {
            return Ok(value);
        }
        if self.sample.is_empty() {
            self.sample = self.sample();
        }
        let sampled = self.sample.len();
        let near = (at as u128 * sampled as u128 / self.count.max(1) as u128) as usize;
        let mut margin = MARGIN;
        // the place in the sample the value is known to be below, or above, once a pass did not find it
        let (mut under, mut over): (Option<usize>, Option<usize>) = (None, None);
        loop {
            // (what the last pass copied is of no use)
            self.around = None;
            let room = loop {
                match self.run.room(self.copies(2 * margin)) {
                    Ok(room) => break room,
                    Err(error) if margin <= LEAST_MARGIN => return Err(error),
                    Err(_) => margin = (margin / 2).max(LEAST_MARGIN),
                }
            };
            let (low, high) = match (under, over) {
                (Some(under), _) => (under.saturating_sub(2 * margin), under),
                (_, Some(over)) => (over, over + 2 * margin),
                _ => (near.saturating_sub(margin), near + margin),
            };
            let mut around = self.look_around(low, high)?;
            if let Some(value) = around.value(at) {
                self.around = Some((around, room));
                return Ok(value);
            }
            // each pass goes on where the last one ended, so that the search gets to an end of the sample at the
            // latest, past which there is no bound
            (under, over) = if at < around.below {
                (Some(low), None)
            } else {
                (None, Some(high))
            };
            margin *= 4;
        }
    }

    /// What the copies of the values take that lie between so many of the sample.
    fn copies(&self, sampled: usize) -> usize {
        let copied = sampled as u128 * self.count as u128 / self.sample.len().max(1) as u128;
        (copied as usize).min(self.count) * HELD * size_of::<T>()
    }

    /// Counts and copies the values around those at the places `low` and `high` of the sample. Its first place and those
    /// past its end are no bounds.
    fn look_around(&self, low: usize, high: usize) -> Result<Around<T>> {
        let low = (low > 0).then(|| self.sample[low]);
        let high = self.sample.get(high).copied();
        let parts: Vec<&[T]> = self.lists.iter().flat_map(|list| list.chunks(PART)).collect();
        let found: Vec<parking_lot::Mutex<Option<Around<T>>>> =
            parts.iter().map(|_| parking_lot::Mutex::new(None)).collect();
        self.run.run(parts.len(), &|part| {
            pintaildb_common::interrupt::check()?;
            *found[part].lock() = Some(Around::of(parts[part], low, high));
            Ok(())
        })?;
        let found: Vec<Around<T>> = found.into_iter().filter_map(parking_lot::Mutex::into_inner).collect();
        let mut all = Around {
            low,
            high,
            below: 0,
            lows: 0,
            highs: 0,
            between: Vec::with_capacity(found.iter().map(|part| part.between.len()).sum()),
        };
        for part in found {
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

/// Values that cut all others into gaps, in order: those below the first, those that are the same as it, those between it
/// and the second, and so on. So a gap of an odd number is of one value.
struct Cuts<K> {
    keys: Vec<K>,
}

impl<K: Copy + Ord> Cuts<K> {
    /// The gap a value of this key is in, found without a branch, as no one can tell which it is.
    #[inline]
    fn gap(&self, key: K) -> usize {
        let mut below = 0;
        let mut left = self.keys.len();
        while left > 1 {
            let half = left / 2;
            below += usize::from(self.keys[below + half - 1] < key) * half;
            left -= half;
        }
        let Some(&cut) = self.keys.get(below) else {
            return 0;
        };
        2 * below + usize::from(cut < key) + usize::from(cut <= key)
    }
}

/// How many of some values are in each gap, and those of the gaps wanted, by half the number of the gap.
struct Gaps<T> {
    counts: Vec<usize>,
    values: Vec<Vec<T>>,
}

impl<T: KeptNumber> Gaps<T> {
    fn of(values: &[T], cuts: &Cuts<T::Key>, copied: &[bool]) -> Self {
        // (in turns, as a count that goes up by one again and again waits for itself)
        let mut counts = vec![[0_usize; 4]; copied.len()];
        let mut kept = vec![Vec::new(); copied.len().div_ceil(2)];
        let mut places = [(0_u16, 0_u16); BLOCK];
        for block in values.chunks(BLOCK) {
            let mut len = 0;
            for (row, value) in block.iter().enumerate() {
                let gap = cuts.gap(value.key());
                counts[gap][row % 4] += 1;
                places[len] = (row as u16, gap as u16);
                len += usize::from(copied[gap]);
            }
            for &(row, gap) in &places[..len] {
                kept[usize::from(gap) / 2].push(block[usize::from(row)]);
            }
        }
        Self {
            counts: counts.iter().map(|counts| counts.iter().sum()).collect(),
            values: kept,
        }
    }
}

/// Places in a gap, and the values there.
struct Wanted<'a, T> {
    /// how many values are below the gap
    start: usize,
    places: &'a [usize],
    pieces: parking_lot::Mutex<Vec<Vec<T>>>,
}

impl<T: KeptNumber> Wanted<'_, T> {
    fn find(&self) -> Vec<(usize, T)> {
        let mut values = std::mem::take(&mut *self.pieces.lock()).concat();
        let sorted = self.places.len() >= SORTED_PLACES;
        if sorted {
            values.sort_unstable_by_key(|value| value.key());
        }
        let mut value = |at: usize| {
            if sorted {
                values[at]
            } else {
                *values.select_nth_unstable_by_key(at, |value| value.key()).1
            }
        };
        self.places.iter().map(|&at| (at, value(at - self.start))).collect()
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
            // together: few, next to each other, and so many that they take several passes
            for (from, step) in [
                (last / 4, last / 4 + 1),
                (last / 2, 1),
                (0, last / 100 + 1),
                (0, last / 3000 + 1),
            ] {
                let places: Vec<usize> = (from..=last).step_by(step).take(3000).collect();
                let mut ranks = Ranks::new(lists.clone(), run);
                ranks.look_for(&places).unwrap();
                assert!(
                    ranks.found.len() * 10 >= places.len() * 9,
                    "{} of {}",
                    ranks.found.len(),
                    places.len()
                );
                for &at in &places {
                    assert!(
                        ranks.value(at).unwrap().key() == sorted[at].key(),
                        "place {at} of {}",
                        values.len()
                    );
                }
            }
        }
    }

    /// A limit on memory, and what the searches asked of it.
    struct Tight {
        limit: usize,
        given: std::cell::Cell<usize>,
        passes: std::cell::Cell<usize>,
    }

    impl Tight {
        fn new(limit: usize) -> Self {
            Self {
                limit,
                given: std::cell::Cell::default(),
                passes: std::cell::Cell::default(),
            }
        }
    }

    impl Help for Tight {
        fn run(&self, parts: usize, task: &Task) -> Result<()> {
            self.passes.set(self.passes.get() + 1);
            alone(parts, task)
        }

        fn room(&self, bytes: usize) -> Result<Room> {
            if bytes > self.limit {
                return Err(pintaildb_common::Error::new(
                    pintaildb_common::ErrorKind::OutOfMemory,
                    "no room",
                ));
            }
            self.given.set(self.given.get().max(bytes));
            Ok(Box::new(()))
        }
    }

    /// Little room makes for more passes, and changes no value.
    #[test]
    fn passes_fit_the_room_there_is() {
        const N: usize = 400_000;
        let values: Vec<i64> = (0..N as i64).map(|i| i * 7919 % N as i64).collect();
        let places: Vec<usize> = (0..N).step_by(N / 101).collect();
        let mut passes = Vec::new();
        // (3.2 MB of values)
        for limit in [usize::MAX, 800_000, 40_000] {
            let help = Tight::new(limit);
            let mut ranks = Ranks::new(vec![&values], &help);
            ranks.look_for(&places).unwrap();
            for &at in &places {
                assert_eq!(ranks.value(at).unwrap(), at as i64);
            }
            assert!(help.given.get() <= limit && help.given.get() > 0);
            passes.push(help.passes.get());
        }
        assert!(passes[0] < passes[1] && passes[1] < passes[2], "{passes:?}");
        // and without any room the query fails
        let help = Tight::new(0);
        assert!(Ranks::new(vec![&values], &help).value(N / 2).is_err());
    }

    /// A sample that is far off: the search goes on from where it ended, up or down, and gets there with little room too.
    #[test]
    fn a_search_goes_on_where_it_ended() {
        const N: i64 = 400_000;
        let values: Vec<i64> = (0..N).map(|i| i * 7919 % N).collect();
        let (dense_below, dense_above) = (|i: i64| i * i * 2 / 5, |i: i64| N - 1 - (999 - i) * (999 - i) * 2 / 5);
        for (limit, most) in [(usize::MAX, 3), (240_000, 20)] {
            for sample in [dense_below as fn(i64) -> i64, dense_above] {
                for at in [0, 100_000, 200_000, 300_000, N as usize - 1] {
                    let help = Tight::new(limit);
                    let mut ranks = Ranks::new(vec![&values], &help);
                    ranks.sample = (0..1000).map(sample).collect();
                    assert_eq!(ranks.value(at).unwrap(), at as i64);
                    assert!(help.given.get() <= limit);
                    assert!(help.passes.get() <= most, "{} passes for {at}", help.passes.get());
                }
            }
        }
    }

    #[test]
    fn many_places_are_all_over() {
        const N: usize = 5_000_000;
        let every = |step: usize| (0..N).step_by(step).collect::<Vec<_>>();
        assert!(are_all_over(&every(N / 101), N) && are_all_over(&every(N / 25), N));
        assert!(!are_all_over(&every(N / 18), N) && !are_all_over(&[0, N / 2, N - 1], N));
        // many of them, but next to each other
        assert!(!are_all_over(&(N / 2..N / 2 + 1000).collect::<Vec<_>>(), N) && !are_all_over(&[], N));
    }

    #[test]
    fn places_are_those_of_a_sort() {
        const N: i64 = 300_000;
        let mixed = |i: i64| i.wrapping_mul(0x9E37_79B9_7F4A_7C15_u64 as i64) >> 20;
        check(&(0..N).map(mixed).collect::<Vec<_>>(), 5);
        check(&(0..N).collect::<Vec<_>>(), 1);
        check(&(0..N).rev().collect::<Vec<_>>(), 8);
        check(&(0..N).rev().collect::<Vec<_>>(), 1);
        check(&(0..N).map(|i| -i / 1000).collect::<Vec<_>>(), 1);
        // in order but for the last one
        check(&(0..N).chain([5]).collect::<Vec<_>>(), 1);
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
