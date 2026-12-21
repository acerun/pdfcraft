//! Elastic persistent thread pool implementing [`craft::host::Jobs`] for native builds.
//!
//! Replaces per-job OS thread spawning (`ThreadJobs`) so short-lived queue lanes (texture renders,
//! text extraction, folder listings, opens, shared-review sync) reuse warm threads instead of
//! paying thread creation and teardown on every job. The pool ceiling is deliberately generous
//! (`max(16, cores * 4)`) so `TextureLoader` wrapper jobs forwarding to
//! `pdfcraft_render::RenderRuntime::render_blocking` never starve `opens`, `ocr`, `export`, or
//! `review_jobs`.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use craft::host::Jobs;

/// How long an idle worker thread waits for new work before exiting cleanly.
const IDLE_TTL: Duration = Duration::from_secs(30);

/// Minimum worker ceiling so I/O and render-forwarding lanes never starve one another on small CPUs.
const MIN_MAX_THREADS: usize = 16;

type Task = Box<dyn FnOnce() + Send>;

struct State {
    queue: VecDeque<Task>,
    total_workers: usize,
    idle_workers: usize,
    shutting_down: bool,
}

struct PoolInner {
    state: Mutex<State>,
    cv: Condvar,
    max_threads: usize,
    idle_ttl: Duration,
    next_worker_id: AtomicUsize,
}

/// Elastic persistent thread pool for [`craft::host::Jobs`].
pub(crate) struct PooledJobs {
    inner: Arc<PoolInner>,
}

impl Default for PooledJobs {
    fn default() -> Self {
        Self::new()
    }
}

impl PooledJobs {
    /// Creates a pool with ceiling `max(16, cores * 4)` and a 30-second idle worker TTL.
    pub(crate) fn new() -> Self {
        let cores = std::thread::available_parallelism().map_or(4, std::num::NonZeroUsize::get);
        Self::with_limits(cores.saturating_mul(4).max(MIN_MAX_THREADS), IDLE_TTL)
    }

    fn with_limits(max_threads: usize, idle_ttl: Duration) -> Self {
        let inner = PoolInner {
            state: Mutex::new(State { queue: VecDeque::new(), total_workers: 0, idle_workers: 0, shutting_down: false }),
            cv: Condvar::new(),
            max_threads: max_threads.max(1),
            idle_ttl,
            next_worker_id: AtomicUsize::new(1),
        };
        Self { inner: Arc::new(inner) }
    }

    fn spawn_worker(&self) -> bool {
        let worker_id = self.inner.next_worker_id.fetch_add(1, Ordering::Relaxed);
        let inner = Arc::clone(&self.inner);
        std::thread::Builder::new().name(format!("pdfcraft-jobs-{worker_id}")).spawn(move || worker_loop(inner)).is_ok()
    }
}

impl Jobs for PooledJobs {
    fn spawn(&self, _name: &str, job: Box<dyn FnOnce() + Send>) {
        let should_spawn = {
            let mut state = lock(&self.inner.state);
            if state.shutting_down {
                return;
            }
            state.queue.push_back(job);
            let need_worker = state.queue.len() > state.idle_workers && state.total_workers < self.inner.max_threads;
            if need_worker {
                state.total_workers += 1;
            }
            need_worker
        };

        if should_spawn {
            if !self.spawn_worker() {
                let dropped = {
                    let mut state = lock(&self.inner.state);
                    state.total_workers = state.total_workers.saturating_sub(1);
                    // Match `ThreadJobs`: if no worker exists to run queued work, drop the job instead of leaking it.
                    (state.total_workers == 0).then(|| state.queue.pop_back()).flatten()
                };
                drop(dropped);
            }
        } else {
            self.inner.cv.notify_one();
        }
    }

    fn runs_inline(&self) -> bool {
        false
    }
}

impl Drop for PooledJobs {
    fn drop(&mut self) {
        let dropped = {
            let mut state = lock(&self.inner.state);
            state.shutting_down = true;
            std::mem::take(&mut state.queue)
        };
        self.inner.cv.notify_all();
        drop(dropped);
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Ensures `total_workers` is decremented even if unwinding bypasses normal worker exit.
struct WorkerGuard<'a> {
    inner: &'a PoolInner,
    accounted: bool,
}

impl Drop for WorkerGuard<'_> {
    fn drop(&mut self) {
        if self.accounted {
            let mut state = lock(&self.inner.state);
            state.total_workers = state.total_workers.saturating_sub(1);
        }
    }
}

fn worker_loop(inner: Arc<PoolInner>) {
    let mut guard = WorkerGuard { inner: &inner, accounted: true };
    while let Some(job) = next_task(&inner, &mut guard) {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(job));
    }
}

/// Waits up to `inner.idle_ttl` for the next task. Decrements `total_workers` under the lock
/// before returning `None` so `spawn()` never observes a dying worker as still active.
fn next_task(inner: &PoolInner, worker_guard: &mut WorkerGuard<'_>) -> Option<Task> {
    let mut state = lock(&inner.state);
    if let Some(job) = state.queue.pop_front() {
        return Some(job);
    }
    if state.shutting_down {
        retire_worker(&mut state, worker_guard);
        return None;
    }

    state.idle_workers += 1;
    let deadline = Instant::now() + inner.idle_ttl;
    loop {
        if let Some(job) = state.queue.pop_front() {
            state.idle_workers = state.idle_workers.saturating_sub(1);
            return Some(job);
        }
        if state.shutting_down {
            state.idle_workers = state.idle_workers.saturating_sub(1);
            retire_worker(&mut state, worker_guard);
            return None;
        }
        let remaining = deadline.checked_duration_since(Instant::now()).unwrap_or(Duration::ZERO);
        if remaining.is_zero() {
            state.idle_workers = state.idle_workers.saturating_sub(1);
            retire_worker(&mut state, worker_guard);
            return None;
        }
        let (guard, wait_result) = inner.cv.wait_timeout(state, remaining).unwrap_or_else(PoisonError::into_inner);
        state = guard;
        if wait_result.timed_out() && state.queue.is_empty() {
            state.idle_workers = state.idle_workers.saturating_sub(1);
            retire_worker(&mut state, worker_guard);
            return None;
        }
    }
}

fn retire_worker(state: &mut State, worker_guard: &mut WorkerGuard<'_>) {
    state.total_workers = state.total_workers.saturating_sub(1);
    worker_guard.accounted = false;
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Barrier, mpsc};
    use std::thread::ThreadId;
    use std::time::{Duration, Instant};

    use craft::host::Jobs;

    use super::{PooledJobs, lock};

    fn wait_for_workers(pool: &PooledJobs, expected: usize, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            if lock(&pool.inner.state).total_workers == expected {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn reuses_idle_worker_thread_across_sequential_jobs() {
        let pool = PooledJobs::with_limits(4, Duration::from_secs(5));
        assert!(!pool.runs_inline());

        let (tx, rx) = mpsc::channel::<ThreadId>();
        let tx_first = tx.clone();
        pool.spawn(
            "first",
            Box::new(move || {
                let _ = tx_first.send(std::thread::current().id());
            }),
        );
        let first = rx.recv_timeout(Duration::from_secs(2)).expect("first job finished");

        let deadline = Instant::now() + Duration::from_secs(2);
        while lock(&pool.inner.state).idle_workers == 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(2));
        }

        pool.spawn(
            "second",
            Box::new(move || {
                let _ = tx.send(std::thread::current().id());
            }),
        );
        let second = rx.recv_timeout(Duration::from_secs(2)).expect("second job finished");

        assert_eq!(first, second, "sequential jobs reuse the warm worker thread");
        assert_eq!(lock(&pool.inner.state).total_workers, 1);
    }

    #[test]
    fn runs_concurrent_jobs_without_starvation() {
        let pool = PooledJobs::with_limits(4, Duration::from_secs(5));
        let barrier = Arc::new(Barrier::new(4));
        let done = Arc::new(AtomicUsize::new(0));
        let (tx, rx) = mpsc::channel();
        for _ in 0..4 {
            let barrier = Arc::clone(&barrier);
            let done = Arc::clone(&done);
            let tx = tx.clone();
            pool.spawn(
                "concurrent",
                Box::new(move || {
                    barrier.wait();
                    if done.fetch_add(1, Ordering::SeqCst) + 1 == 4 {
                        let _ = tx.send(());
                    }
                }),
            );
        }
        rx.recv_timeout(Duration::from_secs(5)).expect("all 4 jobs reached the barrier concurrently");
    }

    #[test]
    fn idle_workers_exit_after_ttl() {
        let pool = PooledJobs::with_limits(2, Duration::from_millis(40));
        let (tx, rx) = mpsc::channel();
        pool.spawn(
            "short",
            Box::new(move || {
                let _ = tx.send(());
            }),
        );
        rx.recv_timeout(Duration::from_secs(2)).expect("job ran");
        assert!(wait_for_workers(&pool, 0, Duration::from_secs(2)), "idle worker exited after TTL");
    }

    #[test]
    fn drop_shuts_down_idle_workers_promptly() {
        let pool = PooledJobs::with_limits(2, Duration::from_secs(60));
        let inner = Arc::clone(&pool.inner);
        let (tx, rx) = mpsc::channel();
        pool.spawn(
            "keep-idle",
            Box::new(move || {
                let _ = tx.send(());
            }),
        );
        rx.recv_timeout(Duration::from_secs(2)).expect("job ran");
        drop(pool);
        let deadline = Instant::now() + Duration::from_secs(2);
        while lock(&inner.state).total_workers != 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(lock(&inner.state).total_workers, 0, "dropping the pool wakes and exits idle workers");
    }

    #[test]
    fn panicking_job_does_not_wedge_pool() {
        let pool = PooledJobs::with_limits(1, Duration::from_secs(5));
        pool.spawn("panic", Box::new(|| panic!("synthetic job failure")));
        let (tx, rx) = mpsc::channel();
        pool.spawn(
            "after",
            Box::new(move || {
                let _ = tx.send(());
            }),
        );
        rx.recv_timeout(Duration::from_secs(2)).expect("subsequent job ran after a panicking job");
    }
}
