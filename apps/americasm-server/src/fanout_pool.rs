//! 100% safe Rust persistent parked worker pool for multi-core snapshot and reliable fanout.
//!
//! Replaces per-tick `std::thread::scope` OS thread creation (which spawned/joined up to 16 OS
//! threads × 25 Hz = 400 Win32 thread creates/s) with a lazily-initialized pool of persistent
//! parked worker threads that wake via `Condvar` and park again immediately after each chunk.
//!
//! Obeys `#![forbid(unsafe_code)]` with zero external dependencies; small servers
//! (`< PARALLEL_FANOUT_THRESHOLD` clients) never spawn any background threads at all.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};

type BoxedTask = Box<dyn FnOnce() + Send + 'static>;

struct WorkerMailbox {
    task: Option<BoxedTask>,
    shutdown: bool,
}

struct ParkedWorker {
    mailbox: Arc<(Mutex<WorkerMailbox>, Condvar)>,
    handle: Option<JoinHandle<()>>,
}

impl ParkedWorker {
    fn spawn(idx: usize) -> Option<Self> {
        let mailbox = Arc::new((
            Mutex::new(WorkerMailbox {
                task: None,
                shutdown: false,
            }),
            Condvar::new(),
        ));
        let mb_clone = Arc::clone(&mailbox);
        let handle = thread::Builder::new()
            .name(format!("am-fanout-{idx}"))
            .spawn(move || worker_loop(mb_clone))
            .ok()?;
        Some(Self {
            mailbox,
            handle: Some(handle),
        })
    }

    fn submit(&self, task: BoxedTask) {
        let (lock, cvar) = &*self.mailbox;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        guard.task = Some(task);
        cvar.notify_one();
    }
}

impl Drop for ParkedWorker {
    fn drop(&mut self) {
        {
            let (lock, cvar) = &*self.mailbox;
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            guard.shutdown = true;
            guard.task = None;
            cvar.notify_one();
        }
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn worker_loop(mailbox: Arc<(Mutex<WorkerMailbox>, Condvar)>) {
    let (lock, cvar) = &*mailbox;
    loop {
        let task = {
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            while !guard.shutdown && guard.task.is_none() {
                guard = cvar.wait(guard).unwrap_or_else(|e| e.into_inner());
            }
            if guard.shutdown {
                return;
            }
            guard.task.take()
        };
        if let Some(task) = task {
            // Panic containment: each submitted wrapper already catches panics, and this outer
            // guard guarantees the persistent worker thread never exits abnormally.
            let _ = catch_unwind(AssertUnwindSafe(task));
        }
    }
}

struct BatchBarrier<R> {
    results: Vec<Option<R>>,
    completed: usize,
    panics: usize,
}

/// Persistent parked worker pool executing parallel fanout batches with zero `unsafe` code
/// and zero per-tick OS thread spawns.
pub struct FanoutWorkerPool {
    max_bg_workers: usize,
    workers: Vec<ParkedWorker>,
}

impl FanoutWorkerPool {
    /// Creates a lazily-initialized pool that will spawn at most `max_total_workers - 1`
    /// persistent parked background threads on the first parallel dispatch.
    pub fn new(max_total_workers: usize) -> Self {
        Self {
            max_bg_workers: max_total_workers.saturating_sub(1),
            workers: Vec::new(),
        }
    }

    /// Returns the number of currently live persistent background worker threads (`0` until first
    /// parallel dispatch).
    #[inline]
    pub fn spawned_bg_workers(&self) -> usize {
        self.workers.len()
    }

    fn ensure_workers(&mut self, needed_bg: usize) {
        let target = needed_bg.min(self.max_bg_workers);
        while self.workers.len() < target {
            let next_idx = self.workers.len() + 1;
            match ParkedWorker::spawn(next_idx) {
                Some(w) => self.workers.push(w),
                None => {
                    tracing::warn!(next_idx, "failed to spawn persistent fanout worker");
                    break;
                }
            }
        }
    }

    /// Runs `worker_fn` across every item in `items` using the calling thread (`items[0]`) and
    /// persistent parked background workers (`items[1..]`), returning results in exact input order
    /// alongside the caught panic count.
    pub fn dispatch<T, R, F>(&mut self, mut items: Vec<T>, worker_fn: F) -> (Vec<Option<R>>, usize)
    where
        T: Send + 'static,
        R: Send + 'static,
        F: Fn(T) -> R + Send + Sync + 'static,
    {
        let total = items.len();
        if total == 0 {
            return (Vec::new(), 0);
        }
        if total == 1 || self.max_bg_workers == 0 {
            let mut out = Vec::with_capacity(total);
            let mut panics = 0usize;
            for item in items {
                match catch_unwind(AssertUnwindSafe(|| worker_fn(item))) {
                    Ok(r) => out.push(Some(r)),
                    Err(_) => {
                        panics += 1;
                        out.push(None);
                    }
                }
            }
            return (out, panics);
        }

        self.ensure_workers(total - 1);
        let active_bg = (total - 1).min(self.workers.len());
        if active_bg == 0 {
            let mut out = Vec::with_capacity(total);
            let mut panics = 0usize;
            for item in items {
                match catch_unwind(AssertUnwindSafe(|| worker_fn(item))) {
                    Ok(r) => out.push(Some(r)),
                    Err(_) => {
                        panics += 1;
                        out.push(None);
                    }
                }
            }
            return (out, panics);
        }

        let func = Arc::new(worker_fn);
        let mut results_init = Vec::with_capacity(total);
        for _ in 0..total {
            results_init.push(None);
        }
        let barrier = Arc::new((
            Mutex::new(BatchBarrier {
                results: results_init,
                completed: 0,
                panics: 0,
            }),
            Condvar::new(),
        ));

        // Extract tail items (`1 + active_bg .. total`) for local fallback if fewer OS threads spawned,
        // then submit `1..=active_bg` to persistent parked background workers.
        let extra_tail: Vec<T> = items.drain((1 + active_bg)..).collect();
        let bg_items: Vec<T> = items.drain(1..).collect();
        let first_item = items.pop().expect("non-empty items");

        for (bg_idx, item) in bg_items.into_iter().enumerate() {
            let slot_idx = bg_idx + 1;
            let func_clone = Arc::clone(&func);
            let barrier_clone = Arc::clone(&barrier);
            self.workers[bg_idx].submit(Box::new(move || {
                let res = catch_unwind(AssertUnwindSafe(|| func_clone(item)));
                let (lock, cvar) = &*barrier_clone;
                let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                match res {
                    Ok(val) => guard.results[slot_idx] = Some(val),
                    Err(_) => guard.panics += 1,
                }
                guard.completed += 1;
                cvar.notify_one();
            }));
        }

        // Execute chunk 0 (and any unscheduled tail chunks) directly on the calling thread.
        let mut local_panics = 0usize;
        let first_res = match catch_unwind(AssertUnwindSafe(|| func(first_item))) {
            Ok(v) => Some(v),
            Err(_) => {
                local_panics += 1;
                None
            }
        };
        let mut tail_results: Vec<Option<R>> = Vec::with_capacity(extra_tail.len());
        for item in extra_tail {
            match catch_unwind(AssertUnwindSafe(|| func(item))) {
                Ok(v) => tail_results.push(Some(v)),
                Err(_) => {
                    local_panics += 1;
                    tail_results.push(None);
                }
            }
        }

        // Wait until all persistent background workers finish their chunks for this tick.
        let (lock, cvar) = &*barrier;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        while guard.completed < active_bg {
            guard = cvar.wait(guard).unwrap_or_else(|e| e.into_inner());
        }
        guard.results[0] = first_res;
        for (offset, val) in tail_results.into_iter().enumerate() {
            guard.results[1 + active_bg + offset] = val;
        }
        let total_panics = guard.panics + local_panics;
        let results = std::mem::take(&mut guard.results);
        (results, total_panics)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn persistent_pool_reuses_same_threads_across_100_ticks() {
        let mut pool = FanoutWorkerPool::new(4);
        assert_eq!(
            pool.spawned_bg_workers(),
            0,
            "lazy start until first dispatch"
        );

        let mut seen_ids: HashSet<thread::ThreadId> = HashSet::new();
        let mut sum = 0u64;

        for tick in 0..100u64 {
            let items: Vec<(u64, u64)> = (0..4u64).map(|i| (tick, i)).collect();
            let (results, panics) = pool.dispatch(items, |(t, i)| (t + i, thread::current().id()));
            assert_eq!(panics, 0);
            for res in results {
                let (val, tid) = res.expect("chunk succeeded");
                seen_ids.insert(tid);
                sum += val;
            }
        }

        assert_eq!(pool.spawned_bg_workers(), 3);
        assert!(
            seen_ids.len() <= 4,
            "pool must reuse parked OS threads without spawning per tick (saw {})",
            seen_ids.len()
        );
        let expected: u64 = (0..100u64).map(|t| 4 * t + 6).sum();
        assert_eq!(sum, expected);
    }

    #[test]
    fn persistent_pool_contains_worker_panics_cleanly() {
        let mut pool = FanoutWorkerPool::new(3);
        let (results, panics) = pool.dispatch(vec![0usize, 1, 2], |idx| {
            if idx == 1 {
                panic!("simulated worker fault");
            }
            idx * 10
        });
        assert_eq!(panics, 1);
        assert_eq!(results, vec![Some(0), None, Some(20)]);

        // Subsequent dispatch must still succeed cleanly with zero leaked state.
        let (results2, panics2) = pool.dispatch(vec![10u32, 20, 30], |v| v + 1);
        assert_eq!(panics2, 0);
        assert_eq!(results2, vec![Some(11), Some(21), Some(31)]);
    }
}
