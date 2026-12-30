//! The order of what threads make of the morsels of a pipeline: each gives what it made when it is done with a morsel,
//! and gets back what is now next in the order one thread would have made it in.

use std::collections::BTreeMap;

/// What the bits of a batch index above the morsels of a pipeline are: which pipeline it is of. Where an index has 32
/// bits (WASM), 4 million morsels of a pipeline and 1024 pipelines have to do.
pub(super) const PIPELINE_SHIFT: usize = if usize::BITS == 64 { 40 } else { 22 };

#[derive(Debug)]
pub(crate) struct MorselOrder<T> {
    /// the morsel that goes next
    next: usize,
    /// what was made of morsels that were done before `next` was
    ready: BTreeMap<usize, T>,
    /// the threads at work on a pipeline
    threads: usize,
}

impl<T> Default for MorselOrder<T> {
    fn default() -> Self {
        Self {
            next: 0,
            ready: BTreeMap::new(),
            threads: 0,
        }
    }
}

impl<T> MorselOrder<T> {
    /// A thread starts on a pipeline (`local_sink_state`). The first one of a pipeline finds no other: the pipeline
    /// counts its morsels from the start again, as that of the rows a join found no match for does after the join's.
    /// (A thread leaves only once there are no more morsels, so one that comes after the others left gets none.)
    pub fn start_thread(&mut self) {
        if self.threads == 0 && self.ready.is_empty() {
            self.next = 0;
        }
        self.threads += 1;
    }

    /// A thread is done with a pipeline (`combine_local`).
    pub fn end_thread(&mut self) {
        self.threads = self.threads.saturating_sub(1);
    }

    /// Whether threads are at work on a pipeline.
    pub fn has_threads(&self) -> bool {
        self.threads > 0
    }

    /// Whether what is made of `batch` goes next.
    pub fn is_next(&self, batch: usize) -> bool {
        self.next == batch
    }

    /// Takes what was made of the morsel `batch`, all of it, and gives what goes next, in order.
    pub fn done(&mut self, batch: usize, made: T) -> Vec<T> {
        let mut next = Vec::new();
        if batch >> PIPELINE_SHIFT != self.next >> PIPELINE_SHIFT {
            // the first morsel of another pipeline
            next = self.rest();
            self.next = batch >> PIPELINE_SHIFT << PIPELINE_SHIFT;
        }
        if batch < self.next {
            next.push(made);
            return next;
        }
        self.ready.insert(batch, made);
        while let Some(made) = self.ready.remove(&self.next) {
            next.push(made);
            self.next += 1;
        }
        next
    }

    /// What waits for a morsel that never came, in order.
    pub fn rest(&mut self) -> Vec<T> {
        std::mem::take(&mut self.ready).into_values().collect()
    }
}

/// What threads make of the morsels of a pipeline where what was made of two that follow each other can be combined into
/// one, such as the states of an aggregate that goes by the order of its rows. What is made of a morsel is combined with
/// what is there of its neighbours at once, so that no more wait than there are morsels still being worked on, and one:
/// about as many as threads, however many morsels there are and however long one of them takes.
#[derive(Debug)]
pub(crate) struct MorselRuns<T> {
    /// by the first morsel of each run of morsels that are done, the last one and what was made of the run
    runs: BTreeMap<usize, (usize, T)>,
    /// the threads at work on a pipeline
    threads: usize,
}

impl<T> Default for MorselRuns<T> {
    fn default() -> Self {
        Self {
            runs: BTreeMap::new(),
            threads: 0,
        }
    }
}

impl<T> MorselRuns<T> {
    /// A thread starts on a pipeline (`local_sink_state`).
    pub fn start_thread(&mut self) {
        self.threads += 1;
    }

    /// Takes what was made of the morsel `batch`, all of it. `combine` puts what was made of later rows, its second
    /// argument, behind that of the rows just before them.
    pub fn done<E>(
        &mut self,
        batch: usize,
        mut made: T,
        mut combine: impl FnMut(&mut T, T) -> Result<(), E>,
    ) -> Result<(), E> {
        let (mut first, mut last) = (batch, batch);
        if let Some((_, after)) = self.runs.remove_entry(&(batch + 1)) {
            combine(&mut made, after.1)?;
            last = after.0;
        }
        let before = self.runs.range(..batch).next_back().map(|(&first, run)| (first, run.0));
        if let Some((start, end)) = before
            && end + 1 == batch
            && let Some((_, mut run)) = self.runs.remove(&start)
        {
            combine(&mut run, made)?;
            (first, made) = (start, run);
        }
        let twice = self.runs.insert(first, (last, made));
        debug_assert!(twice.is_none(), "a morsel is done once");
        Ok(())
    }

    /// A thread is done with a pipeline (`combine_local`). The last one gets what was made of it, in order: a pipeline
    /// that comes after counts its morsels from the start again, as that of the rows a join found no match for does.
    /// (A thread leaves only once there are no more morsels, so one that comes after the others left gets none.)
    pub fn end_thread(&mut self) -> Vec<T> {
        self.threads = self.threads.saturating_sub(1);
        if self.threads > 0 {
            return Vec::new();
        }
        std::mem::take(&mut self.runs)
            .into_values()
            .map(|(_, made)| made)
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn morsels_come_in_order() {
        let mut order = MorselOrder::default();
        order.start_thread();
        order.start_thread();
        assert!(order.is_next(0));
        assert!(order.done(1, "b").is_empty());
        assert!(order.done(3, "d").is_empty());
        assert_eq!(order.done(0, "a"), ["a", "b"]);
        assert_eq!(order.done(2, "c"), ["c", "d"]);
        order.end_thread();
        order.end_thread();
        // another pipeline, from 0 again
        order.start_thread();
        assert!(order.done(1, "f").is_empty());
        assert_eq!(order.done(0, "e"), ["e", "f"]);
        // and one that counts from its own start
        let start = 2 << PIPELINE_SHIFT;
        assert!(order.done(start + 1, "h").is_empty());
        assert_eq!(order.done(start, "g"), ["g", "h"]);
        assert!(order.done(start + 3, "i").is_empty());
        assert_eq!(order.rest(), ["i"]);
    }

    #[test]
    fn neighbours_are_combined() {
        fn append(text: &mut String, more: String) -> Result<(), ()> {
            text.push_str(&more);
            Ok(())
        }
        let mut runs = MorselRuns::default();
        for _ in 0..2 {
            // the second time as another pipeline, from 0 again
            runs.start_thread();
            runs.start_thread();
            for (batch, made) in [(1, "b"), (3, "d"), (2, "c"), (6, "g"), (5, "f"), (0, "a")] {
                runs.done(batch, made.to_string(), append).unwrap();
            }
            assert_eq!(runs.runs.len(), 2);
            assert!(runs.end_thread().is_empty());
            assert_eq!(runs.end_thread(), ["abcd", "fg"]);
        }
        // of any order in which up to 4 morsels are worked on at once, few wait
        runs.start_thread();
        let mut working: Vec<usize> = (0..4).collect();
        let (mut next, mut pick) = (4, 7_usize);
        while !working.is_empty() {
            pick = pick.wrapping_mul(31).wrapping_add(11);
            // the first one takes longest
            let at = if working.len() > 1 {
                1 + pick % (working.len() - 1)
            } else {
                0
            };
            let batch = working.remove(at);
            runs.done(batch, format!("{batch},"), append).unwrap();
            assert!(runs.runs.len() <= working.len() + 1);
            if next < 1000 {
                working.push(next);
                next += 1;
            }
        }
        let all: String = (0..1000).map(|batch| format!("{batch},")).collect();
        assert_eq!(runs.end_thread(), [all]);
    }
}
