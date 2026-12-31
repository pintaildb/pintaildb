//! Room on the stack for recursion over nested queries: printing, binding, optimizing, planning, running and dropping
//! a query recurse once or more for each level it nests, on the thread that asks for it, whose stack can be as small
//! as the 2 MiB of a thread Rust starts. The work stays on that thread, as what it reads from thread-locals needs;
//! only its stack changes.

/// How much stack is always left at a point that calls [`ensure`]. What runs there without calling it again, such as
/// dropping the plan below it, has to fit.
const LEFT: usize = if cfg!(debug_assertions) { 4 << 20 } else { 1 << 20 };

/// What [`ensure`] adds when less is left.
const SEGMENT: usize = if cfg!(debug_assertions) { 64 << 20 } else { 16 << 20 };

/// The stack a level of nesting takes at most, in the passes that recurse over a whole plan. A release build took 33 KiB
/// for a subquery in FROM, which the binder counts as three levels, and 74 KiB for one with an operator for each clause
/// a SELECT can have.
const PER_LEVEL: usize = if cfg!(debug_assertions) { 512 << 10 } else { 64 << 10 };

/// The stack that a character of a statement can take in what recurses over its syntax tree alone: copying, comparing
/// or dropping it. A release build took 1.4 KiB for a level of the tree, which is written in two characters or more.
const PER_CHARACTER: usize = if cfg!(debug_assertions) { 16 << 10 } else { 1 << 10 };

/// The most levels a query can nest: what [`with_levels`] makes room for.
pub const MAX_LEVELS: usize = 10_000;

/// Runs `work`, on a new part of stack if little is left. For the functions that recurse.
#[inline]
pub fn ensure<R>(work: impl FnOnce() -> R) -> R {
    grow(LEFT, SEGMENT, work)
}

/// Runs `work`, which recurses over something that nests `levels` deep, with room for all of them.
pub fn with_levels<R>(levels: usize, work: impl FnOnce() -> R) -> R {
    with_room(levels.min(MAX_LEVELS).saturating_mul(PER_LEVEL), work)
}

/// Runs `work`, which recurses over the syntax tree of a statement of `length` characters, with room for it. The parser
/// lets no more than `max_expression_depth` levels nest.
pub fn with_text<R>(length: usize, max_expression_depth: usize, work: impl FnOnce() -> R) -> R {
    let characters = length.min(max_expression_depth.saturating_mul(4));
    with_room(
        characters
            .saturating_mul(PER_CHARACTER)
            .min(MAX_LEVELS.saturating_mul(PER_LEVEL)),
        work,
    )
}

fn with_room<R>(room: usize, work: impl FnOnce() -> R) -> R {
    // the system gives the memory of a stack as it is used, so a large one costs little
    let left = room.saturating_add(LEFT);
    grow(left, left.saturating_add(SEGMENT), work)
}

#[cfg(not(target_family = "wasm"))]
#[inline]
fn grow<R>(left: usize, segment: usize, work: impl FnOnce() -> R) -> R {
    stacker::maybe_grow(left, segment, work)
}

/// WASM has the one stack its module is linked with, and no way to move to another.
#[cfg(target_family = "wasm")]
#[inline]
fn grow<R>(_left: usize, _segment: usize, work: impl FnOnce() -> R) -> R {
    work()
}

/// The file that is there while little stack is left, in a WASM build with a file system that knows
/// (`crates/pintaildb-wasm/js/files.js`). The engine that runs a module keeps the calls on a stack of its own, which the
/// module cannot see, and ends the module when it is full.
const FULL: &str = "/.pintaildb/stack-is-full";

/// Whether so little stack is left that going deeper has to be an error. Never where [`ensure`] can add some.
#[inline]
pub fn is_full() -> bool {
    cfg!(target_family = "wasm") && std::fs::metadata(FULL).is_ok()
}

/// What a query that [`is_full`] stops fails with.
pub const TOO_DEEP: &str = "The query nests too deep for the stack there is";

#[cfg(test)]
mod tests {
    fn sum(depth: u64) -> u64 {
        super::ensure(|| {
            let filler = std::hint::black_box([depth; 128]);
            if depth == 0 { 0 } else { filler[7] + sum(depth - 1) }
        })
    }

    #[test]
    fn recursion_does_not_end_with_the_stack() {
        let run = || {
            std::thread::Builder::new()
                .stack_size(256 << 10)
                .spawn(|| sum(100_000))
                .unwrap()
                .join()
                .unwrap()
        };
        assert_eq!(run(), 100_000 * 100_001 / 2);
    }

    #[test]
    fn a_panic_passes_through() {
        let caught = std::panic::catch_unwind(|| super::with_levels(1000, || panic!("from below")));
        assert_eq!(*caught.unwrap_err().downcast::<&str>().unwrap(), "from below");
    }
}
