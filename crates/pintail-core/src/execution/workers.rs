// Ported from duckdb/src/parallel/task_scheduler.cpp (`TaskScheduler`) @ rust-port-baseline
//
//! The threads queries run their parallel work on (`TaskScheduler`'s threads): started once, the first time a query
//! asks for them, and kept for every query after, as C++ keeps its scheduler's threads. Starting threads for each
//! pipeline cost about a tenth of a millisecond each time, which a query with many pipelines paid many times.
//!
//! Work given to the threads may borrow what the caller has, as with [`std::thread::scope`]: the calls below return
//! once every task is done. A thread that waits for tasks of its own runs other tasks meanwhile, so a task may itself
//! give the threads work.

use parking_lot::Mutex;
use std::sync::OnceLock;

/// The stack of each thread: what expressions and operators nested deep in a plan take.
const WORKER_STACK_SIZE: usize = 8 << 20;

static POOL: OnceLock<rayon::ThreadPool> = OnceLock::new();

/// The threads, one per core.
fn pool() -> &'static rayon::ThreadPool {
    POOL.get_or_init(|| {
        let threads = std::thread::available_parallelism().map_or(4, |n| n.get());
        rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .thread_name(|index| format!("pintail-worker-{index}"))
            .stack_size(WORKER_STACK_SIZE)
            .build()
            .expect("the worker threads start")
    })
}

/// Runs `work` on one of the threads, where rayon's parallel calls in it use them all.
/// What a task carries from the thread that starts it: the time zone of the statement (ICU) and the file system of
/// its database.
fn carried<T>(work: impl FnOnce() -> T) -> impl FnOnce() -> T {
    let zone = crate::function::icu::current();
    let file_system = crate::execution::file_system::current_file_system();
    move || crate::execution::file_system::with_file_system(file_system, || crate::function::icu::with_zone(zone, work))
}

pub(crate) fn install<T: Send>(work: impl FnOnce() -> T + Send) -> T {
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
    });
    results
        .into_iter()
        .map(|slot| slot.into_inner().expect("every task ran"))
        .collect()
}

/// Runs `task` on `count` threads at once, each with its index, and gives what they returned, in that order.
pub(crate) fn scoped<T: Send>(count: usize, task: impl Fn(usize) -> T + Sync) -> Vec<T> {
    let task = &task;
    run_all((0..count).map(|index| move || task(index)).collect())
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

    #[test]
    fn tasks_can_give_work_themselves() {
        let total = scoped(4, |outer| {
            scoped(4, |inner| outer * 4 + inner).into_iter().sum::<usize>()
        });
        assert_eq!(total.into_iter().sum::<usize>(), (0..16).sum::<usize>());
    }
}
