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
//! What it runs meanwhile may be any task of any query. So it must not hold a lock then that a task asks for: the task
//! would wait for its own thread. What runs under such a lock runs on threads of its own instead ([`on_own_threads`]).
//!
//! The threads take tasks in a loop of their own ([`take_tasks`]), and one without a task sleeps until there is one, as
//! C++'s threads wait on a semaphore. rayon's loop has it call `sched_yield` some 30 times first: on a machine with
//! other work to do, macOS then lets it wait behind that work, and it came to the next pipeline when most of that was
//! done.

use parking_lot::Mutex;
use pintaildb_common::Result;
use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, MutexGuard, OnceLock, Weak};
use std::thread::Thread;
use std::time::Duration;

/// The stack of each thread: what expressions and operators nested deep in a plan take.
const WORKER_STACK_SIZE: usize = 8 << 20;

/// How long a thread without work sleeps during an [`install`], whose work rayon gives out without a word to us.
const INSTALLED_SLEEP: Duration = Duration::from_micros(50);

/// Whether the build can start no threads: WASM without its threads proposal. Queries then run on the calling thread.
const ONE_THREAD: bool = cfg!(all(target_family = "wasm", not(target_feature = "atomics")));

static POOL: OnceLock<rayon::ThreadPool> = OnceLock::new();

/// The threads, one per core.
fn pool() -> &'static rayon::ThreadPool {
    POOL.get_or_init(|| {
        if ONE_THREAD {
            // the calling thread is the pool: it runs the tasks it gave out when it waits for them
            return rayon::ThreadPoolBuilder::new()
                .num_threads(1)
                .use_current_thread()
                .build()
                .expect("a pool of the calling thread");
        }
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

/// The threads of what runs apart from the shared ones ([`on_own_threads`]), started when it first has several tasks.
pub(crate) struct OwnThreads {
    count: usize,
    pool: OnceLock<rayon::ThreadPool>,
}

thread_local! {
    /// the threads that what runs on this thread uses in place of the shared ones
    static OWN: RefCell<Weak<OwnThreads>> = const { RefCell::new(Weak::new()) };
}

impl OwnThreads {
    /// Those of the calling thread, if it has some.
    fn here() -> Option<Arc<Self>> {
        // with one thread there are no others to have
        if ONE_THREAD {
            return None;
        }
        OWN.with_borrow(Weak::upgrade)
    }

    fn pool(self: &Arc<Self>) -> &rayon::ThreadPool {
        self.pool.get_or_init(|| {
            let own = Arc::downgrade(self);
            rayon::ThreadPoolBuilder::new()
                .num_threads(self.count)
                .thread_name(|index| format!("pintail-subquery-{index}"))
                .stack_size(WORKER_STACK_SIZE)
                .start_handler(move |_| OWN.set(own.clone()))
                .build()
                .expect("the threads of a subquery start")
        })
    }
}

/// Runs `work` apart from the shared threads, while the calling thread holds a lock that they may wait for: what it has
/// for several threads goes to `threads` that are its own, started then. They are told to end when `work` is done.
///
/// If the caller is one of the shared threads (or of another subquery's), it only waits, as it would take other tasks
/// while it waits for its own: `work` runs on a thread started for it, with what the caller has of the query's. Any other
/// thread (the connection's, a fragment's) takes no tasks, and runs `work` itself. It may not give its tasks to the shared
/// threads either, as they could all wait for the lock.
pub(crate) fn on_own_threads<T: Send>(threads: usize, work: impl FnOnce() -> T + Send) -> T {
    struct Restore(Weak<OwnThreads>);
    impl Drop for Restore {
        fn drop(&mut self) {
            OWN.set(std::mem::take(&mut self.0));
        }
    }
    let own = Arc::new(OwnThreads {
        count: threads.max(1),
        pool: OnceLock::new(),
    });
    if !is_worker() {
        let _restore = Restore(OWN.replace(Arc::downgrade(&own)));
        return work();
    }
    let context = super::exchange::FragmentContext::capture();
    std::thread::scope(|scope| {
        let run = || {
            OWN.set(Arc::downgrade(&own));
            context.enter(work)
        };
        std::thread::Builder::new()
            .name("pintail-subquery".into())
            .stack_size(WORKER_STACK_SIZE)
            .spawn_scoped(scope, run)
            .expect("the thread of a subquery starts")
            .join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
    })
}

/// The threads for fragments that the calling thread starts on threads of theirs and then waits for: its own ones, if it
/// has some. If it is itself one of a pool, they get one of their own: every thread of that pool could wait for fragments,
/// and none would be left for them.
pub(crate) fn for_fragments() -> Option<Arc<OwnThreads>> {
    match is_worker() {
        true => Some(Arc::new(OwnThreads {
            count: 1,
            pool: OnceLock::new(),
        })),
        false => OwnThreads::here(),
    }
}

/// Runs `work` on this new thread, which uses `threads` ([`for_fragments`]) in place of the shared ones.
pub(crate) fn with_threads<T>(threads: Option<Arc<OwnThreads>>, work: impl FnOnce() -> T) -> T {
    OWN.set(threads.as_ref().map(Arc::downgrade).unwrap_or_default());
    let done = work();
    drop(threads);
    done
}

/// Whether the calling thread uses threads of its own, not the shared ones.
#[cfg(test)]
pub(crate) fn has_own_threads() -> bool {
    OwnThreads::here().is_some()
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
    if let Some(own) = OwnThreads::here() {
        return own.pool().install(carried(work));
    }
    sleeping().installed += 1;
    let _installed = Installed;
    wake(usize::MAX);
    pool().install(carried(work))
}

/// Whether the calling thread is one of the threads, or of those that a subquery or fragments have for themselves.
pub(crate) fn is_worker() -> bool {
    // the only thread is in the pool, but no other thread waits for it
    !ONE_THREAD && rayon::current_thread_index().is_some()
}

/// Checks in debug builds that the calling thread may wait for an exchange, for rows or for room: not one of a pool, as
/// the fragments that make the rows or read them may need that thread. A pipeline waits on the thread that runs it, which
/// for a fragment is one of its own. Only a gather may wait on a pool's thread: its fragments use none of that pool.
pub(crate) fn assert_may_wait() {
    debug_assert!(!is_worker(), "a thread that fragments share waits for an exchange");
}

/// Where [`scope`] gives the threads tasks.
pub(crate) struct Scope<'a, 'scope> {
    scope: &'a rayon::Scope<'scope>,
    shared: bool,
}

impl<'scope> Scope<'_, 'scope> {
    /// Runs `task` on one of the threads as soon as one is free.
    pub(crate) fn spawn(&self, task: impl FnOnce() + Send + 'scope) {
        let task = carried(task);
        self.scope.spawn(move |_| task());
        if self.shared {
            wake(1);
        }
    }
}

/// Runs `work` on the calling thread, which gives the threads tasks as it finds them, and returns once all are done.
pub(crate) fn scope<'scope, T>(work: impl FnOnce(&Scope<'_, 'scope>) -> T) -> T {
    let own = OwnThreads::here();
    let shared = own.is_none();
    let threads = own.as_ref().map_or_else(|| pool(), |own| own.pool());
    threads.in_place_scope(|scope| work(&Scope { scope, shared }))
}

/// Runs each of `tasks` on a thread at once, and gives what they returned, in their order, once all are done.
pub(crate) fn run_all<T: Send, F: FnOnce() -> T + Send>(tasks: Vec<F>) -> Vec<T> {
    let own = OwnThreads::here();
    if own.is_some() && tasks.len() < 2 {
        return tasks.into_iter().map(|task| task()).collect();
    }
    let results: Vec<Mutex<Option<T>>> = tasks.iter().map(|_| Mutex::new(None)).collect();
    let threads = own.as_ref().map_or_else(|| pool(), |own| own.pool());
    threads.in_place_scope(|scope| {
        for (task, slot) in tasks.into_iter().zip(&results) {
            let task = carried(task);
            scope.spawn(move |_| *slot.lock() = Some(task()));
        }
        if own.is_none() {
            wake(results.len());
        }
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

    /// Every task asks for what one of them computes under a lock, on several threads that start more tasks: with the
    /// shared threads, the one that computes would get such a task while it waits, and wait for itself.
    #[test]
    fn what_tasks_wait_for_runs_on_threads_of_its_own() {
        let (done, finished) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let shared = pool().current_num_threads();
            for _ in 0..50 {
                let result = Mutex::new(None);
                let compute = || {
                    assert!(OwnThreads::here().is_some());
                    let sums = scoped(3, |outer| {
                        std::thread::sleep(Duration::from_micros(200));
                        // one of the three threads, which also gives work to the others
                        assert!(rayon::current_num_threads() == 3 && OwnThreads::here().is_some());
                        scoped(4, |inner| outer * inner).iter().sum::<usize>()
                    });
                    sums.iter().sum::<usize>()
                };
                let asked = scoped(4 * shared, |_| {
                    assert!(OwnThreads::here().is_none());
                    *result.lock().get_or_insert_with(|| on_own_threads(3, compute))
                });
                assert_eq!(asked, vec![18; 4 * shared]);
            }
            done.send(()).unwrap();
        });
        finished
            .recv_timeout(Duration::from_secs(60))
            .expect("no task waits for itself");
    }

    /// The other way round: a thread that is none of the shared ones computes, while they all wait for the result.
    #[test]
    fn what_all_shared_threads_wait_for_needs_none_of_them() {
        let (done, finished) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let result = Mutex::new(None);
            let mut held = result.lock();
            std::thread::scope(|scope| {
                let asked = scope.spawn(|| scoped(4 * pool().current_num_threads(), |_| *result.lock()));
                std::thread::sleep(Duration::from_millis(300));
                *held = Some(on_own_threads(3, || scoped(6, |index| index).iter().sum::<usize>()));
                drop(held);
                assert!(asked.join().unwrap().iter().all(|sum| *sum == Some(15)));
            });
            done.send(()).unwrap();
        });
        finished
            .recv_timeout(Duration::from_secs(60))
            .expect("the shared threads aren't needed");
    }

    /// One task needs no threads but the one that runs it, and a panic goes on to the caller.
    #[test]
    fn threads_of_its_own_start_when_there_are_several_tasks() {
        let started = scoped(1, |_| {
            on_own_threads(8, || {
                assert_eq!(run_all(vec![|| 5]), [5]);
                OwnThreads::here().expect("those of this thread").pool.get().is_some()
            })
        });
        assert_eq!(started, [false]);
        let caught = scoped(1, |_| {
            std::panic::catch_unwind(|| on_own_threads(2, || -> usize { panic!("in the subquery") })).is_err()
        });
        assert_eq!(caught, [true]);
        // a thread that is none of the shared ones stays, and has its own threads until it is done
        let here = std::thread::current().id();
        assert!(on_own_threads(2, || OwnThreads::here().is_some()
            && std::thread::current().id() == here));
        assert!(OwnThreads::here().is_none());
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
