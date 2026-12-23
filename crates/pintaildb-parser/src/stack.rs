//! Room on the stack for recursion over nested queries: printing, binding, optimizing, planning, running and dropping
//! a query recurse once or more for each level it nests, on the thread that asks for it, whose stack can be as small
//! as the 2 MiB of a thread Rust starts. The work stays on that thread, as what it reads from thread-locals needs;
//! only its stack changes.

/// How much stack is always left at a point that calls [`ensure`]. What runs there without calling it again, such as
/// dropping the plan below it, has to fit.
const LEFT: usize = if cfg!(debug_assertions) { 4 << 20 } else { 1 << 20 };

/// What [`ensure`] adds when less is left.
const SEGMENT: usize = if cfg!(debug_assertions) { 64 << 20 } else { 16 << 20 };

/// The stack a level of nesting takes at most, in the passes that recurse over a whole plan.
const PER_LEVEL: usize = if cfg!(debug_assertions) { 512 << 10 } else { 64 << 10 };

/// The most levels a query can nest: what [`with_levels`] makes room for.
pub const MAX_LEVELS: usize = 10_000;

/// How many levels to make room for ([`with_levels`]) for what recurses over the syntax tree of `sql` alone: copying,
/// comparing or dropping it takes a small part of what a level of a plan does, so one is enough for 16 characters. No
/// more than `max_expression_depth` nest, which queries and the expressions in them count apart.
pub fn levels_of_text(sql: &str, max_expression_depth: usize) -> usize {
    (sql.len() / 16).min(max_expression_depth.saturating_mul(2))
}

/// Runs `work`, on a new part of stack if little is left. For the functions that recurse.
#[inline]
pub fn ensure<R>(work: impl FnOnce() -> R) -> R {
    stacker::maybe_grow(LEFT, SEGMENT, work)
}

/// Runs `work`, which recurses over something that nests `levels` deep, with room for all of them.
pub fn with_levels<R>(levels: usize, work: impl FnOnce() -> R) -> R {
    let needed = LEFT + levels.min(MAX_LEVELS) * PER_LEVEL;
    // the system gives the memory of a stack as it is used, so a large one costs little
    stacker::maybe_grow(needed, needed + SEGMENT, work)
}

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
