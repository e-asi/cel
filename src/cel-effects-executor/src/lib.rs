//! Bounded, supervised external-effect worker pool (#35: lock-free MPMC `Injector` queue).
//! Never execute blocking external API calls on Actor scheduler workers.
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use crossbeam_deque::{Injector, Steal};
use crossbeam_utils::CachePadded;

type Task = Box<dyn FnOnce() + Send + 'static>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SubmitError {
    Full,
    Closed,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    pub submitted: usize,
    pub completed: usize,
    pub panicked: usize,
    pub rejected: usize,
}

#[derive(Default)]
struct Counts {
    submitted: AtomicUsize,
    completed: AtomicUsize,
    panicked: AtomicUsize,
    rejected: AtomicUsize,
}

const CLOSED_BIT: usize = 1;
const IN_FLIGHT_UNIT: usize = 2;

struct Inner {
    queue: Injector<Task>,
    /// Bit 0 = `CLOSED_BIT`; bits `1..` = number of in-flight `try_submit` producers.
    admission: CachePadded<AtomicUsize>,
    /// Exact queued task count (not yet stolen by a worker); `usize::MAX` means unbounded.
    queued: CachePadded<AtomicUsize>,
    capacity: Option<usize>,
    sleepers: CachePadded<AtomicUsize>,
    wake_lock: Mutex<u64>,
    wake_cvar: Condvar,
    counts: Counts,
}

impl Inner {
    #[inline]
    fn notify_one_sleeper(&self) {
        if self.sleepers.load(Ordering::Acquire) > 0 {
            let mut epoch = self.wake_lock.lock().unwrap_or_else(|p| p.into_inner());
            *epoch = epoch.wrapping_add(1);
            self.wake_cvar.notify_one();
        }
    }

    fn seal(&self) {
        let prev = self.admission.fetch_or(CLOSED_BIT, Ordering::AcqRel);
        if (prev & CLOSED_BIT) == 0 {
            let mut epoch = self.wake_lock.lock().unwrap_or_else(|p| p.into_inner());
            *epoch = epoch.wrapping_add(1);
            self.wake_cvar.notify_all();
        }
    }

    #[inline]
    fn pop_task(&self) -> Option<Task> {
        loop {
            match self.queue.steal() {
                Steal::Success(task) => {
                    if self.capacity.is_some() {
                        self.queued.fetch_sub(1, Ordering::AcqRel);
                    }
                    return Some(task);
                }
                Steal::Retry => std::hint::spin_loop(),
                Steal::Empty => return None,
            }
        }
    }
}

#[derive(Clone)]
pub struct EffectHandle {
    inner: Arc<Inner>,
}

impl EffectHandle {
    /// Lock-free nonblocking MPMC task submission (#35).
    /// Rejected task closures are always dropped outside any lock so native destructors
    /// may safely re-enter `EffectHandle` methods without deadlocking.
    pub fn try_submit(&self, task: impl FnOnce() + Send + 'static) -> Result<(), SubmitError> {
        let inner = &self.inner;
        let mut cur = inner.admission.load(Ordering::Acquire);
        loop {
            if (cur & CLOSED_BIT) != 0 {
                inner.counts.rejected.fetch_add(1, Ordering::Relaxed);
                drop(task);
                return Err(SubmitError::Closed);
            }
            match inner.admission.compare_exchange_weak(
                cur,
                cur + IN_FLIGHT_UNIT,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => break,
                Err(actual) => cur = actual,
            }
        }

        if let Some(cap) = inner.capacity {
            let mut q = inner.queued.load(Ordering::Acquire);
            loop {
                if q >= cap {
                    let prev = inner.admission.fetch_sub(IN_FLIGHT_UNIT, Ordering::AcqRel);
                    if prev == (CLOSED_BIT | IN_FLIGHT_UNIT) {
                        let mut epoch = inner.wake_lock.lock().unwrap_or_else(|p| p.into_inner());
                        *epoch = epoch.wrapping_add(1);
                        inner.wake_cvar.notify_all();
                    }
                    inner.counts.rejected.fetch_add(1, Ordering::Relaxed);
                    drop(task);
                    return Err(SubmitError::Full);
                }
                match inner.queued.compare_exchange_weak(
                    q,
                    q + 1,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                ) {
                    Ok(_) => break,
                    Err(actual) => q = actual,
                }
            }
        }

        let boxed: Task = Box::new(task);
        inner.queue.push(boxed);
        inner.counts.submitted.fetch_add(1, Ordering::Relaxed);
        let prev = inner.admission.fetch_sub(IN_FLIGHT_UNIT, Ordering::AcqRel);
        if prev == (CLOSED_BIT | IN_FLIGHT_UNIT) {
            let mut epoch = inner.wake_lock.lock().unwrap_or_else(|p| p.into_inner());
            *epoch = epoch.wrapping_add(1);
            inner.wake_cvar.notify_all();
        } else {
            inner.notify_one_sleeper();
        }
        Ok(())
    }

    pub fn stats(&self) -> Stats {
        let c = &self.inner.counts;
        Stats {
            submitted: c.submitted.load(Ordering::Relaxed),
            completed: c.completed.load(Ordering::Relaxed),
            panicked: c.panicked.load(Ordering::Relaxed),
            rejected: c.rejected.load(Ordering::Relaxed),
        }
    }

    #[inline]
    pub fn is_closed(&self) -> bool {
        (self.inner.admission.load(Ordering::Acquire) & CLOSED_BIT) != 0
    }
}

pub struct EffectExecutor {
    handle: EffectHandle,
    workers: Vec<JoinHandle<()>>,
}

impl EffectExecutor {
    pub fn new(worker_count: usize, queue_capacity: usize) -> Result<Self, &'static str> {
        if worker_count == 0 || queue_capacity == 0 {
            return Err("effect executor worker count and capacity must be positive");
        }
        Self::spawn_workers(worker_count, Some(queue_capacity))
    }

    pub fn unbounded(worker_count: usize) -> Result<Self, &'static str> {
        if worker_count == 0 {
            return Err("effect executor worker count must be positive");
        }
        Self::spawn_workers(worker_count, None)
    }

    fn spawn_workers(worker_count: usize, capacity: Option<usize>) -> Result<Self, &'static str> {
        let inner = Arc::new(Inner {
            queue: Injector::new(),
            admission: CachePadded::new(AtomicUsize::new(0)),
            queued: CachePadded::new(AtomicUsize::new(0)),
            capacity,
            sleepers: CachePadded::new(AtomicUsize::new(0)),
            wake_lock: Mutex::new(0),
            wake_cvar: Condvar::new(),
            counts: Counts::default(),
        });
        let mut workers = Vec::with_capacity(worker_count);
        for idx in 0..worker_count {
            let state = Arc::clone(&inner);
            let worker = thread::Builder::new()
                .name(format!("cel-effect-{idx}"))
                .stack_size(512 * 1024)
                .spawn(move || {
                loop {
                    if let Some(task) = state.pop_task() {
                        let result = catch_unwind(AssertUnwindSafe(task));
                        if result.is_err() {
                            state.counts.panicked.fetch_add(1, Ordering::Relaxed);
                        }
                        state.counts.completed.fetch_add(1, Ordering::Relaxed);
                        continue;
                    }
                    // Brief spin before parking to avoid syscall jitter under bursty submission.
                    let mut found = None;
                    for _ in 0..16 {
                        std::hint::spin_loop();
                        if let Some(t) = state.pop_task() {
                            found = Some(t);
                            break;
                        }
                    }
                    if let Some(task) = found {
                        let result = catch_unwind(AssertUnwindSafe(task));
                        if result.is_err() {
                            state.counts.panicked.fetch_add(1, Ordering::Relaxed);
                        }
                        state.counts.completed.fetch_add(1, Ordering::Relaxed);
                        continue;
                    }
                    state.sleepers.fetch_add(1, Ordering::SeqCst);
                    let guard = state.wake_lock.lock().unwrap_or_else(|p| p.into_inner());
                    // Re-check queue and sealed+drained termination condition under wake_lock.
                    if let Some(task) = state.pop_task() {
                        state.sleepers.fetch_sub(1, Ordering::SeqCst);
                        drop(guard);
                        let result = catch_unwind(AssertUnwindSafe(task));
                        if result.is_err() {
                            state.counts.panicked.fetch_add(1, Ordering::Relaxed);
                        }
                        state.counts.completed.fetch_add(1, Ordering::Relaxed);
                        continue;
                    }
                    if state.admission.load(Ordering::Acquire) == CLOSED_BIT
                        && state.queue.is_empty()
                    {
                        state.sleepers.fetch_sub(1, Ordering::SeqCst);
                        drop(guard);
                        break;
                    }
                    let _guard = state
                        .wake_cvar
                        .wait(guard)
                        .unwrap_or_else(|p| p.into_inner());
                    state.sleepers.fetch_sub(1, Ordering::SeqCst);
                }
                })
                .map_err(|_| "failed to spawn effect executor worker thread")?;
            workers.push(worker);
        }
        Ok(Self {
            handle: EffectHandle { inner },
            workers,
        })
    }

    pub fn handle(&self) -> EffectHandle {
        self.handle.clone()
    }

    pub fn shutdown_detached(mut self) {
        self.handle.inner.seal();
        self.workers.clear();
    }

    pub fn shutdown(&mut self) {
        self.handle.inner.seal();
        for worker in self.workers.drain(..) {
            let _ = worker.join();
        }
    }
}

impl Drop for EffectExecutor {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;
    use std::sync::mpsc;
    use std::time::Duration;

    #[test]
    fn accepted_tasks_run_without_using_the_actor_scheduler() {
        let mut pool = EffectExecutor::new(4, 32).unwrap();
        let completed = Arc::new(AtomicUsize::new(0));
        for _ in 0..32 {
            let flag = Arc::clone(&completed);
            pool.handle()
                .try_submit(move || {
                    flag.fetch_add(1, Ordering::SeqCst);
                })
                .unwrap();
        }
        pool.shutdown();
        assert_eq!(completed.load(Ordering::SeqCst), 32);
        assert_eq!(pool.handle().stats().completed, 32);
        assert!(pool.handle().is_closed());
    }

    #[test]
    fn panicking_effect_does_not_destroy_the_pool() {
        let mut pool = EffectExecutor::new(1, 4).unwrap();
        let flag = Arc::new(AtomicBool::new(false));
        pool.handle()
            .try_submit(|| panic!("isolated effect panic"))
            .unwrap();
        let done = Arc::clone(&flag);
        pool.handle()
            .try_submit(move || {
                done.store(true, Ordering::Release);
            })
            .unwrap();
        pool.shutdown();
        assert!(flag.load(Ordering::Acquire));
        assert_eq!(pool.handle().stats().panicked, 1);
    }

    #[test]
    fn rejected_task_destructor_can_reenter_pool_without_deadlock() {
        struct Reenter {
            handle: EffectHandle,
            dropped: Arc<AtomicBool>,
        }
        impl Drop for Reenter {
            fn drop(&mut self) {
                let _ = self.handle.is_closed();
                self.dropped.store(true, Ordering::Release);
            }
        }
        let mut pool = EffectExecutor::new(1, 1).unwrap();
        let handle = pool.handle();
        let (started_tx, started_rx) = mpsc::sync_channel(1);
        let (release_tx, release_rx) = mpsc::sync_channel(1);
        handle
            .try_submit(move || {
                started_tx.send(()).unwrap();
                release_rx.recv().unwrap();
            })
            .unwrap();
        started_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        handle.try_submit(|| {}).unwrap(); // fill single queued slot
        let dropped = Arc::new(AtomicBool::new(false));
        let capture = Reenter {
            handle: handle.clone(),
            dropped: Arc::clone(&dropped),
        };
        let result = handle.try_submit(move || {
            let _capture = capture;
        });
        assert_eq!(result, Err(SubmitError::Full));
        assert!(dropped.load(Ordering::Acquire));
        release_tx.send(()).unwrap();
        pool.shutdown();
        assert_eq!(handle.stats().rejected, 1);
    }
}
