//! The order of what threads make of the morsels of a pipeline: each gives what it made when it is done with a morsel,
//! and gets back what is now next in the order one thread would have made it in.

use std::collections::BTreeMap;

/// What the bits of a batch index above the morsels of a pipeline are: which pipeline it is of.
pub(super) const PIPELINE_SHIFT: usize = 40;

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

    /// Whether no thread is at work.
    pub fn is_idle(&self) -> bool {
        self.threads == 0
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
}
