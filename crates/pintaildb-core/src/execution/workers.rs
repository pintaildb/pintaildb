// Ported from cpp-baseline/src/parallel/task_scheduler.cpp (`TaskScheduler`) @ rust-port-baseline
//
//! The threads queries run their parallel work on (`TaskScheduler`'s threads): started once, the first time a query
//! asks for them, and kept for every query after, as C++ keeps its scheduler's threads. Starting threads for each
//! pipeline cost about a tenth of a millisecond each time, which a query with many pipelines paid many times.
//!
//! Work given to the threads may borrow what the caller has, as with [`std::thread::scope`]: the calls below return
//! once every task is done. A thread that waits for tasks of its own runs other tasks meanwhile, so a task may itself
//! give the threads work.
//!
//! The threads take tasks in a loop of their own ([`take_tasks`]), and one without a task sleeps until there is one, as
//! C++'s threads wait on a semaphore. rayon's loop has it call `sched_yield` some 30 times first: on a machine with
//! other work to do, macOS then lets it wait behind that work, and it came to the next pipeline when most of that was
//! done.

use parking_lot::Mutex;
use pintaildb_common::Result;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, MutexGuard, OnceLock};
use std::thread::Thread;
use std::time::Duration;

/// The stack of each thread: what expressions and operators nested deep in a plan take.
const WORKER_STACK_SIZE: usize = 8 << 20;

/// How long a thread without work sleeps during an [`install`], whose work rayon gives out without a word to us.
const INSTALLED_SLEEP: Duration = Duration::from_micros(50);

static POOL: OnceLock<rayon::ThreadPool> = OnceLock::new();

/// The threads, one per core.
fn pool() -> &'static rayon::ThreadPool {
    POOL.get_or_init(|| {
        let threads = std::thread::available_parallelism().map_or(4, |n| n.get());
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .thread_name(|index| format!("pintail-worker-{index}"))
            .stack_size(WORKER_STACK_SIZE)
            .build()
            .expect("the worker threads start");
        // each thread is in this one job for as long as the program runs. None gets a task before it is: one that came
        // to the job while it waits in a task for tasks of its own would never get back to that
        let started = Arc::new(Barrier::new(threads + 1));
        let start = Arc::clone(&started);
        pool.spawn_broadcast(move |_| {
            start.wait();
            take_tasks();
        });
        started.wait();
        pool
    })
}

/// The threads that sleep, and whether they may.
struct Sleeping {
    /// each with the flag that tells it to get up, as a thread may also wake without being told
    threads: Vec<(Thread, Arc<AtomicBool>)>,
    /// calls of [`install`] under way
    installed: usize,
}

static SLEEPING: std::sync::Mutex<Sleeping> = std::sync::Mutex::new(Sleeping {
    threads: Vec::new(),
    installed: 0,
});

fn sleeping() -> MutexGuard<'static, Sleeping> {
    // nothing that holds it panics
    SLEEPING.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Runs the tasks there are, one after another: whether there was any.
fn run_pending() -> bool {
    let mut any = false;
    // despite its name this runs a task, and doesn't yield to the system
    while rayon::yield_now() == Some(rayon::Yield::Executed) {
        any = true;
    }
    any
}

/// What each of the threads does: it runs tasks, and sleeps while there are none.
///
/// No task is missed: they are given out before [`wake`] looks for threads that sleep. A thread it doesn't find put
/// itself among those after that, and looks for tasks once more before it sleeps.
fn take_tasks() {
    loop {
        run_pending();
        let up = Arc::new(AtomicBool::new(false));
        let may_sleep = {
            let mut sleeping = sleeping();
            if sleeping.installed == 0 {
                sleeping.threads.push((std::thread::current(), Arc::clone(&up)));
            }
            sleeping.installed == 0
        };
        if !may_sleep {
            std::thread::park_timeout(INSTALLED_SLEEP);
            continue;
        }
        if run_pending() {
            sleeping().threads.retain(|(_, other)| !Arc::ptr_eq(other, &up));
            continue;
        }
        while !up.load(Ordering::Acquire) {
            std::thread::park();
        }
    }
}

/// Gets up to `count` of the threads that sleep up.
fn wake(count: usize) {
    let threads = {
        let mut sleeping = sleeping();
        let from = sleeping.threads.len().saturating_sub(count);
        sleeping.threads.split_off(from)
    };
    for (thread, up) in threads {
        up.store(true, Ordering::Release);
        thread.unpark();
    }
}

/// What a task carries from the thread that starts it: the time zone of the statement (ICU) and the file system of
/// its database.
fn carried<T>(work: impl FnOnce() -> T) -> impl FnOnce() -> T {
    let zone = crate::function::icu::current();
    let file_system = crate::execution::file_system::current_file_system();
    move || crate::execution::file_system::with_file_system(file_system, || crate::function::icu::with_zone(zone, work))
}

/// Runs `work` on one of the threads, where rayon's parallel calls in it use them all.
pub(crate) fn install<T: Send>(work: impl FnOnce() -> T + Send) -> T {
    struct Installed;
    impl Drop for Installed {
        fn drop(&mut self) {
            sleeping().installed -= 1;
        }
    }
    sleeping().installed += 1;
    let _installed = Installed;
    wake(usize::MAX);
    pool().install(carried(work))
}

/// Runs each of `tasks` on a thread at once, and gives what they returned, in their order, once all are done.
pub(crate) fn run_all<T: Send, F: FnOnce() -> T + Send>(tasks: Vec<F>) -> Vec<T> {
    let results: Vec<Mutex<Option<T>>> = tasks.iter().map(|_| Mutex::new(None)).collect();
    pool().in_place_scope(|scope| {
        for (task, slot) in tasks.into_iter().zip(&results) {
            let task = carried(task);
            scope.spawn(move |_| *slot.lock() = Some(task()));
        }
        wake(results.len());
    });
    results
        .into_iter()
        .map(|slot| slot.into_inner().expect("every task ran"))
        .collect()
}

/// Runs each of `tasks` on up to as many threads as the query has (`threads`), which take them one after another, and
/// gives what they returned, in their order, or the error of the first that failed. Where [`run_all`] runs every task
/// at once, this one keeps to the query's threads: an aggregate merge has a task for each run or partition (49 for TPC-H
/// Q18 at SF1), which took every thread of the machine at once, 16 at `SET threads=2`.
pub(crate) fn each<T: Send, F: FnOnce() -> Result<T> + Send>(tasks: Vec<F>) -> Result<Vec<T>> {
    let threads = super::temporary::current().threads();
    let tasks: Vec<Mutex<Option<F>>> = tasks.into_iter().map(|task| Mutex::new(Some(task))).collect();
    parts(threads, tasks.len(), |index| {
        let task = tasks[index].lock().take().expect("each task runs once");
        task()
    })
}

/// Runs `task` on `count` threads at once, each with its index, and gives what they returned, in that order.
pub(crate) fn scoped<T: Send>(count: usize, task: impl Fn(usize) -> T + Sync) -> Vec<T> {
    let task = &task;
    run_all((0..count).map(|index| move || task(index)).collect())
}

/// Runs `task` for each of `parts` on up to `threads` threads, which take the parts one after another, and gives what it
/// returned for each, or the error of the first part that failed. The tasks have the query's interrupt and memory.
pub(crate) fn parts<T: Send>(threads: usize, parts: usize, task: impl Fn(usize) -> Result<T> + Sync) -> Result<Vec<T>> {
    if threads < 2 || parts < 2 {
        return (0..parts).map(task).collect();
    }
    until(threads.min(parts), |part| {
        (part < parts).then(|| task(part)).transpose()
    })
}

/// [`parts`] where how many there are shows as they are taken: `task` gives nothing for the first index past the last
/// part, and for those after it. The error is that of the first part that failed, and the parts before it all ran.
pub(crate) fn until<T: Send>(threads: usize, task: impl Fn(usize) -> Result<Option<T>> + Sync) -> Result<Vec<T>> {
    if threads < 2 {
        return (0..).map_while(|part| task(part).transpose()).collect();
    }
    let interrupt = super::interrupt::state();
    let memory = super::temporary::current();
    let next = AtomicUsize::new(0);
    let stopped = AtomicBool::new(false);
    let done = scoped(threads, |_| {
        let work = || {
            let mut done = Vec::new();
            while !stopped.load(Ordering::Relaxed) {
                let part = next.fetch_add(1, Ordering::Relaxed);
                let Some(result) = task(part).transpose() else {
                    stopped.store(true, Ordering::Relaxed);
                    break;
                };
                if result.is_err() {
                    stopped.store(true, Ordering::Relaxed);
                }
                done.push((part, result));
            }
            done
        };
        super::interrupt::with_state(interrupt.clone(), || {
            super::temporary::with_memory(Arc::clone(&memory), work)
        })
    });
    let mut done: Vec<(usize, Result<T>)> = done.into_iter().flatten().collect();
    done.sort_unstable_by_key(|(part, _)| *part);
    done.into_iter().map(|(_, result)| result).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tasks_borrow_and_return_in_order() {
        let values: Vec<usize> = (0..100).collect();
        let sums = scoped(8, |index| values.iter().skip(index).step_by(8).sum::<usize>());
        assert_eq!(sums.iter().sum::<usize>(), values.iter().sum::<usize>());
        assert_eq!(sums[0], (0..100).step_by(8).sum::<usize>());
        let mut targets = vec![0usize; 4];
        let doubled = run_all(
            targets
                .iter_mut()
                .enumerate()
                .map(|(i, t)| {
                    move || {
                        *t = i * 2;
                        i
                    }
                })
                .collect(),
        );
        assert_eq!(doubled, vec![0, 1, 2, 3]);
        assert_eq!(targets, vec![0, 2, 4, 6]);
    }

    /// Many small rounds from several threads at once, some with tasks that give work themselves, with rayon's own work
    /// in between and with tasks that panic: a thread that slept when it was needed would leave one waiting forever.
    #[test]
    fn threads_that_sleep_miss_no_work() {
        let (done, finished) = std::sync::mpsc::channel();
        for caller in 0..4usize {
            let done = done.clone();
            std::thread::spawn(move || {
                for round in 0..2000usize {
                    let count = 1 + (round + caller) % 11;
                    assert_eq!(scoped(count, |index| index).len(), count);
                    match (round + caller) % 8 {
                        0 => {
                            let sums = scoped(3, |outer| scoped(5, |inner| outer * inner).iter().sum::<usize>());
                            assert_eq!(sums, [0, 10, 20]);
                        }
                        1 => {
                            use rayon::prelude::*;
                            let sum = install(|| (0..5000usize).into_par_iter().with_max_len(50).sum::<usize>());
                            assert_eq!(sum, 4999 * 2500);
                        }
                        2 => {
                            // as `install` in a task: the sort of a query in a pipeline of another
                            let sums = scoped(2, |_| {
                                use rayon::prelude::*;
                                install(|| (0..1000usize).into_par_iter().with_max_len(10).sum::<usize>())
                            });
                            assert_eq!(sums, [499_500; 2]);
                        }
                        _ => {}
                    }
                    if round % 500 == 3 {
                        let panicked = std::panic::catch_unwind(|| {
                            scoped(4, |index| {
                                assert!(index != 2, "a task that panics, as this test has it")
                            })
                        });
                        assert!(panicked.is_err());
                    }
                }
                done.send(()).unwrap();
            });
        }
        for _ in 0..4 {
            finished
                .recv_timeout(std::time::Duration::from_secs(120))
                .expect("every caller gets its results");
        }
    }

    #[test]
    fn tasks_can_give_work_themselves() {
        let total = scoped(4, |outer| {
            scoped(4, |inner| outer * 4 + inner).into_iter().sum::<usize>()
        });
        assert_eq!(total.into_iter().sum::<usize>(), (0..16).sum::<usize>());
    }
}
