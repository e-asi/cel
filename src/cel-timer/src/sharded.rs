//! Per-worker sharded hierarchical timer wheel service (T2.6b).
//!
//! Each worker owns an isolated cache-padded `HierarchicalWheel` and `DeadlineParker`,
//! eliminating cross-core lock contention on the common local schedule/cancel path.
//! Global capacity is enforced via chunked per-shard leases so steady-state operations
//! avoid bouncing a shared atomic counter while never overbooking total capacity.

use crate::clock::DeadlineParker;
use crate::wheel::{HierarchicalWheel, TimerHandle};
use crate::TimerError;
use std::cell::Cell;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const LEASE_CHUNK: usize = 512;
const FIRE_BATCH: usize = 512;
const COALESCE_WINDOW: Duration = Duration::from_micros(50);

type Action = Box<dyn FnOnce() + Send + 'static>;
type TicketHandler = Arc<dyn Fn(u64) + Send + Sync + 'static>;

enum TimerEntry {
    Action(Action),
    Ticket(u64),
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

fn discard_untrusted<T>(value: T) {
    if let Err(payload) = catch_unwind(AssertUnwindSafe(|| drop(value))) {
        let _ = catch_unwind(AssertUnwindSafe(|| drop(payload)));
    }
}

/// Routed handle identifying both the owning worker shard and its generational wheel slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ShardedTimerId {
    pub worker: u16,
    pub handle: u64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WorkerSleep {
    Awake,
    ParkedInfinite,
    ParkedUntil(Instant),
    /// Short post-burst micro-coalescing sleep (`50us`): absorbs rapid producer
    /// bursts without per-item `futex_wake` / `sched_yield` thrashing, while
    /// waking early whenever a full `FIRE_BATCH` accumulates or shard lease is empty.
    Coalescing(Instant),
}

struct ShardState {
    wheel: HierarchicalWheel<TimerEntry>,
    leased_free: usize,
    sleep: WorkerSleep,
    stopping: bool,
}

#[repr(align(64))]
struct WorkerShard {
    state: Mutex<ShardState>,
    wake: DeadlineParker,
    insert_seq: AtomicUsize,
}

struct Shared {
    shards: Vec<WorkerShard>,
    global_free: AtomicUsize,
    next_affinity: AtomicUsize,
    stopping: AtomicBool,
    on_ticket: Option<TicketHandler>,
    spin_enabled: bool,
}

impl Shared {
    fn acquire_slot(&self, shard_idx: usize) -> Result<MutexGuard<'_, ShardState>, TimerError> {
        let mut state = lock(&self.shards[shard_idx].state);
        if state.stopping {
            return Err(TimerError::Shutdown);
        }
        if self.take_local_or_global_slot(&mut state) {
            return Ok(state);
        }
        drop(state);

        // Fast path — probe peer donor shards via try_lock before all-shard fallback.
        let n = self.shards.len();
        if n > 1 {
            let start = self.next_affinity.fetch_add(1, Ordering::Relaxed);
            for probe in 0..n {
                let donor_idx = (start + probe) % n;
                if donor_idx == shard_idx {
                    continue;
                }
                if let Ok(mut donor) = self.shards[donor_idx].state.try_lock() {
                    if donor.leased_free > 0 {
                        let take = donor.leased_free.min(LEASE_CHUNK);
                        donor.leased_free -= take;
                        drop(donor);
                        let mut target = lock(&self.shards[shard_idx].state);
                        if target.stopping {
                            self.global_free.fetch_add(take, Ordering::AcqRel);
                            return Err(TimerError::Shutdown);
                        }
                        target.leased_free += take - 1;
                        return Ok(target);
                    }
                }
            }
        }

        // Credits can move while a shard is busy. Lock in shard order to get
        // a consistent capacity snapshot, including the destination shard.
        let mut states: Vec<_> = self.shards.iter().map(|shard| lock(&shard.state)).collect();
        let mut target = states.swap_remove(shard_idx);
        if target.stopping {
            return Err(TimerError::Shutdown);
        }
        if !self.take_local_or_global_slot(&mut target) {
            let donor = states
                .iter_mut()
                .find(|state| state.leased_free > 0)
                .ok_or(TimerError::Full)?;
            let take = donor.leased_free.min(LEASE_CHUNK);
            donor.leased_free -= take;
            target.leased_free = take - 1;
        }
        Ok(target)
    }

    fn take_local_or_global_slot(&self, state: &mut ShardState) -> bool {
        if state.leased_free > 0 {
            state.leased_free -= 1;
            return true;
        }
        let claimed = self.claim_global(LEASE_CHUNK);
        if claimed == 0 {
            return false;
        }
        state.leased_free = claimed - 1;
        true
    }

    fn claim_global(&self, want: usize) -> usize {
        let mut cur = self.global_free.load(Ordering::Acquire);
        while cur > 0 {
            let take = cur.min(want);
            match self.global_free.compare_exchange_weak(
                cur,
                cur - take,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return take,
                Err(next) => cur = next,
            }
        }
        0
    }

    fn release_slot(&self, state: &mut ShardState, count: usize) {
        state.leased_free += count;
        if state.leased_free >= LEASE_CHUNK * 2 {
            let give_back = state.leased_free - LEASE_CHUNK;
            state.leased_free -= give_back;
            self.global_free.fetch_add(give_back, Ordering::AcqRel);
        }
    }
}

#[inline]
fn decide_wake(state: &mut ShardState, deadline: Instant) -> bool {
    match state.sleep {
        WorkerSleep::Awake => false,
        WorkerSleep::ParkedInfinite => {
            state.sleep = WorkerSleep::Awake;
            true
        }
        WorkerSleep::ParkedUntil(armed) if deadline < armed => {
            state.sleep = WorkerSleep::Awake;
            true
        }
        WorkerSleep::ParkedUntil(_) => false,
        WorkerSleep::Coalescing(_) => {
            if state.wheel.len() >= FIRE_BATCH || state.leased_free == 0 {
                state.sleep = WorkerSleep::Awake;
                true
            } else {
                false
            }
        }
    }
}

thread_local! {
    static LOCAL_SHARD: Cell<Option<(usize, usize)>> = const { Cell::new(None) };
}

pub struct ShardedTimerService {
    shared: Arc<Shared>,
    workers: Vec<JoinHandle<()>>,
}

impl ShardedTimerService {
    /// Start a per-worker timer service with `worker_count` independent wheels and threads.
    pub fn start(worker_count: usize, total_capacity: usize) -> Self {
        Self::start_inner(worker_count, total_capacity, None)
    }

    /// Start a per-worker timer service with a shared zero-allocation `u64` ticket handler.
    pub fn start_with_ticket_handler(
        worker_count: usize,
        total_capacity: usize,
        on_ticket: impl Fn(u64) + Send + Sync + 'static,
    ) -> Self {
        Self::start_inner(worker_count, total_capacity, Some(Arc::new(on_ticket)))
    }

    fn start_inner(
        worker_count: usize,
        total_capacity: usize,
        on_ticket: Option<TicketHandler>,
    ) -> Self {
        let count = worker_count.clamp(1, u16::MAX as usize);
        let hw_threads = thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1);
        let shards: Vec<WorkerShard> = (0..count)
            .map(|_| WorkerShard {
                state: Mutex::new(ShardState {
                    wheel: HierarchicalWheel::new(),
                    leased_free: 0,
                    sleep: WorkerSleep::Awake,
                    stopping: false,
                }),
                wake: DeadlineParker::default(),
                insert_seq: AtomicUsize::new(0),
            })
            .collect();
        let shared = Arc::new(Shared {
            shards,
            global_free: AtomicUsize::new(total_capacity),
            next_affinity: AtomicUsize::new(0),
            stopping: AtomicBool::new(false),
            on_ticket,
            spin_enabled: hw_threads > count,
        });
        let mut workers = Vec::with_capacity(count);
        for idx in 0..count {
            let ctx = Arc::clone(&shared);
            workers.push(thread::spawn(move || shard_worker_loop(ctx, idx)));
        }
        Self { shared, workers }
    }

    pub fn worker_count(&self) -> usize {
        self.shared.shards.len()
    }

    /// Pick a stable home shard for the current thread (round-robin on first use).
    fn home_worker(&self) -> usize {
        let key = Arc::as_ptr(&self.shared) as usize;
        let count = self.shared.shards.len();
        LOCAL_SHARD
            .try_with(|cell| {
                if let Some((saved_key, idx)) = cell.get() {
                    if saved_key == key {
                        return idx;
                    }
                }
                let idx = self.shared.next_affinity.fetch_add(1, Ordering::Relaxed) % count;
                cell.set(Some((key, idx)));
                idx
            })
            .unwrap_or(0)
    }

    /// Schedule a timer on the calling thread's home worker shard.
    pub fn schedule(
        &self,
        delay: Duration,
        task: impl FnOnce() + Send + 'static,
    ) -> Result<ShardedTimerId, TimerError> {
        let worker = self.home_worker();
        self.schedule_on(worker, delay, task)
    }

    /// Zero-allocation fast path: schedule a `u64` ticket at an exact `Instant` on
    /// the calling thread's pinned home worker shard, preserving strict FIFO order
    /// for equal deadlines registered from the same thread.
    pub fn schedule_ticket_local_at(
        &self,
        deadline: Instant,
        ticket: u64,
    ) -> Result<ShardedTimerId, TimerError> {
        let worker = self.home_worker();
        self.schedule_ticket_at(worker, deadline, ticket)
    }

    /// Zero-allocation fast path: schedule a `u64` ticket at an exact `Instant` on
    /// `worker_idx % worker_count()`, invoking the shared ticket handler on expiry.
    pub fn schedule_ticket_at(
        &self,
        worker_idx: usize,
        deadline: Instant,
        ticket: u64,
    ) -> Result<ShardedTimerId, TimerError> {
        let count = self.shared.shards.len();
        let shard_idx = if worker_idx < count {
            worker_idx
        } else {
            worker_idx % count
        };
        let now = Instant::now();
        let shard = &self.shared.shards[shard_idx];
        let (result, wake) = match self.shared.acquire_slot(shard_idx) {
            Ok(mut state) => {
                let handle = state.wheel.insert_with_now(now, deadline, TimerEntry::Ticket(ticket));
                let seq = shard.insert_seq.load(Ordering::Relaxed);
                shard.insert_seq.store(seq.wrapping_add(1), Ordering::Release);
                let wake = decide_wake(&mut state, deadline);
                (
                    Ok(ShardedTimerId {
                        worker: shard_idx as u16,
                        handle: handle.raw(),
                    }),
                    wake,
                )
            }
            Err(error) => (Err(error), false),
        };
        if wake {
            shard.wake.notify();
        }
        result
    }

    /// Schedule a timer explicitly on `worker_idx % worker_count()`.
    pub fn schedule_on(
        &self,
        worker_idx: usize,
        delay: Duration,
        task: impl FnOnce() + Send + 'static,
    ) -> Result<ShardedTimerId, TimerError> {
        let now = Instant::now();
        let deadline = now
            .checked_add(delay)
            .ok_or(TimerError::DeadlineOverflow)?;
        let count = self.shared.shards.len();
        let shard_idx = if worker_idx < count {
            worker_idx
        } else {
            worker_idx % count
        };
        let shard = &self.shared.shards[shard_idx];
        let mut task: Option<Action> = Some(Box::new(task));
        let (result, wake) = match self.shared.acquire_slot(shard_idx) {
            Ok(mut state) => {
                let handle = state.wheel.insert_with_now(
                    now,
                    deadline,
                    TimerEntry::Action(task.take().expect("task owned by admission")),
                );
                let seq = shard.insert_seq.load(Ordering::Relaxed);
                shard.insert_seq.store(seq.wrapping_add(1), Ordering::Release);
                let wake = decide_wake(&mut state, deadline);
                (
                    Ok(ShardedTimerId {
                        worker: shard_idx as u16,
                        handle: handle.raw(),
                    }),
                    wake,
                )
            }
            Err(error) => (Err(error), false),
        };
        if wake {
            shard.wake.notify();
        }
        if let Some(rejected) = task {
            discard_untrusted(rejected);
        }
        result
    }

    /// Cancel a timer from any thread or worker.
    ///
    /// Linearization point: returns `true` iff the entry was removed from its owning
    /// shard's wheel before that shard's worker popped it for execution. Any captured
    /// callback state is dropped outside the shard mutex.
    pub fn cancel(&self, id: ShardedTimerId) -> bool {
        let Some(shard) = self.shared.shards.get(id.worker as usize) else {
            return false;
        };
        let Some(handle) = TimerHandle::from_raw(id.handle) else {
            return false;
        };
        let cancelled = {
            let mut state = lock(&shard.state);
            let removed = state.wheel.remove(handle);
            if removed.is_some() {
                self.shared.release_slot(&mut state, 1);
            }
            removed
        };
        let Some(entry) = cancelled else {
            return false;
        };
        if let TimerEntry::Action(action) = entry {
            discard_untrusted(action);
        }
        true
    }

    /// Total pending timers across all shards (diagnostic snapshot).
    pub fn pending(&self) -> usize {
        self.shared
            .shards
            .iter()
            .map(|s| lock(&s.state).wheel.len())
            .sum()
    }

    /// Stop all worker shards, drain pending timers, and drop captures outside locks.
    pub fn shutdown(&mut self) {
        self.shared.stopping.store(true, Ordering::Release);
        let mut drained = Vec::new();
        for shard in &self.shared.shards {
            let mut state = lock(&shard.state);
            state.stopping = true;
            state.sleep = WorkerSleep::Awake;
            shard.wake.notify();
            let count = state.wheel.len();
            if count > 0 {
                state.wheel.drain_all(&mut drained);
                let give_back = state.leased_free + count;
                state.leased_free = 0;
                self.shared.global_free.fetch_add(give_back, Ordering::AcqRel);
            } else if state.leased_free > 0 {
                let give_back = state.leased_free;
                state.leased_free = 0;
                self.shared.global_free.fetch_add(give_back, Ordering::AcqRel);
            }
        }
        for entry in drained {
            if let TimerEntry::Action(action) = entry {
                discard_untrusted(action);
            }
        }
        let current = thread::current().id();
        for worker in self.workers.drain(..) {
            if worker.thread().id() == current {
                drop(worker);
            } else {
                let _ = worker.join();
            }
        }
    }
}

impl Drop for ShardedTimerService {
    fn drop(&mut self) {
        self.shutdown();
    }
}

enum HotWait {
    None,
    Spin(usize),
    Coalesce(Instant),
}

fn shard_worker_loop(shared: Arc<Shared>, shard_idx: usize) {
    let shard = &shared.shards[shard_idx];
    let mut fired = Vec::with_capacity(FIRE_BATCH);
    let mut hot = false;
    let mut spun = false;
    loop {
        fired.clear();
        let wait_action = {
            let mut state = lock(&shard.state);
            state.sleep = WorkerSleep::Awake;
            if state.stopping {
                return;
            }
            let next = state.wheel.next_due();
            let now = Instant::now();
            if next.is_some_and(|at| at <= now) {
                let count = state.wheel.expire_due(now, FIRE_BATCH, &mut fired);
                if count > 0 {
                    shared.release_slot(&mut state, count);
                }
                spun = false;
                HotWait::None
            } else if next.is_none() && hot {
                if shared.spin_enabled && !spun {
                    spun = true;
                    HotWait::Spin(shard.insert_seq.load(Ordering::Acquire))
                } else {
                    hot = false;
                    spun = false;
                    let until = now + COALESCE_WINDOW;
                    state.sleep = WorkerSleep::Coalescing(until);
                    HotWait::Coalesce(until)
                }
            } else {
                hot = false;
                spun = false;
                state.sleep = match next {
                    Some(at) => WorkerSleep::ParkedUntil(at),
                    None => WorkerSleep::ParkedInfinite,
                };
                drop(state);
                shard.wake.wait_until(next);
                HotWait::None
            }
        };
        match wait_action {
            HotWait::None => {}
            HotWait::Spin(obs) => {
                for _ in 0..64 {
                    if shard.insert_seq.load(Ordering::Acquire) != obs {
                        break;
                    }
                    std::hint::spin_loop();
                }
                continue;
            }
            HotWait::Coalesce(until) => {
                shard.wake.wait_until(Some(until));
                continue;
            }
        }
        if !fired.is_empty() {
            hot = true;
            let mut drain_it = fired.drain(..);
            loop {
                let res = catch_unwind(AssertUnwindSafe(|| {
                    for entry in drain_it.by_ref() {
                        if shared.stopping.load(Ordering::Acquire) {
                            if let TimerEntry::Action(action) = entry {
                                discard_untrusted(action);
                            }
                            continue;
                        }
                        match entry {
                            TimerEntry::Action(action) => action(),
                            TimerEntry::Ticket(ticket) => {
                                if let Some(handler) = &shared.on_ticket {
                                    handler(ticket);
                                }
                            }
                        }
                    }
                }));
                match res {
                    Ok(()) => break,
                    Err(payload) => discard_untrusted(payload),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn busy_shard_can_return_its_unused_capacity() {
        let service = ShardedTimerService::start(2, 2);
        let delay = Duration::from_secs(60);
        let first = service.schedule_on(0, delay, || {}).unwrap();
        assert!(service.cancel(first));
        assert_eq!(service.pending(), 0);

        let donor = lock(&service.shared.shards[0].state);
        assert_eq!(donor.leased_free, 2);
        assert_eq!(service.shared.global_free.load(Ordering::Acquire), 0);
        let service = &service;
        thread::scope(|scope| {
            let (started, starting) = mpsc::channel();
            let (result, finished) = mpsc::channel();
            scope.spawn(move || {
                started.send(()).unwrap();
                result.send(service.schedule_on(1, delay, || {})).unwrap();
            });
            starting.recv().unwrap();
            let while_locked = finished.recv_timeout(Duration::from_millis(50));
            drop(donor);
            assert_eq!(while_locked, Err(mpsc::RecvTimeoutError::Timeout));
            let id = finished.recv_timeout(Duration::from_secs(5)).unwrap().unwrap();
            assert_eq!(id.worker, 1);
            assert!(service.cancel(id));
        });
    }

    #[test]
    fn shutdown_inside_callback_skips_remaining_entries_in_same_batch() {
        let holder: Arc<Mutex<Option<ShardedTimerService>>> = Arc::new(Mutex::new(None));
        let second_ran = Arc::new(AtomicBool::new(false));
        let (done_tx, done_rx) = mpsc::channel();

        let service = ShardedTimerService::start(1, 8);
        let delay = Duration::from_millis(15);
        let h_cb = Arc::clone(&holder);
        service.schedule_on(0, delay, move || {
            if let Some(mut svc) = h_cb.lock().unwrap().take() {
                svc.shutdown();
            }
            let _ = done_tx.send(());
        }).unwrap();
        let second_flag = Arc::clone(&second_ran);
        service.schedule_on(0, delay, move || {
            second_flag.store(true, Ordering::SeqCst);
        }).unwrap();
        *holder.lock().unwrap() = Some(service);

        done_rx.recv_timeout(Duration::from_secs(2)).expect("first callback did not run");
        thread::sleep(Duration::from_millis(40));
        assert!(
            !second_ran.load(Ordering::SeqCst),
            "second callback in same expired batch must not run after shutdown()"
        );
    }

    #[test]
    fn sharded_timer_quota_steal_fairness() {
        let service = ShardedTimerService::start(4, 32);
        let delay = Duration::from_secs(60);

        // Saturate total capacity (32) on shard 0, then cancel 24 so shard 0 hoards leased_free.
        let mut s0_ids = Vec::new();
        for _ in 0..32 {
            s0_ids.push(service.schedule_on(0, delay, || {}).unwrap());
        }
        assert!(matches!(service.schedule_on(1, delay, || {}), Err(TimerError::Full)));
        for id in s0_ids.drain(..24) {
            assert!(service.cancel(id));
        }
        assert_eq!(service.pending(), 8);

        // Shards 1, 2, 3 each schedule 8 timers (24 total) and must fairly steal shard 0's unused lease.
        let mut stolen = Vec::new();
        for shard in 1..=3 {
            for _ in 0..8 {
                let id = service
                    .schedule_on(shard, delay, || {})
                    .expect("other shards must steal unused leased capacity fairly");
                assert_eq!(id.worker as usize, shard);
                stolen.push(id);
            }
        }
        assert_eq!(service.pending(), 32);
        // 33rd timer must still respect global capacity.
        assert!(matches!(service.schedule_on(2, delay, || {}), Err(TimerError::Full)));

        for id in s0_ids.into_iter().chain(stolen) {
            assert!(service.cancel(id));
        }
        assert_eq!(service.pending(), 0);

        // Multi-round concurrent contention across all 4 shards under tight global capacity (32):
        // verify every shard repeatedly acquires and releases quota without starvation.
        let svc = Arc::new(service);
        let mut handles = Vec::new();
        for shard in 0..4usize {
            let s = Arc::clone(&svc);
            handles.push(std::thread::spawn(move || {
                let mut acquired = 0usize;
                for _ in 0..20 {
                    let mut batch = Vec::new();
                    for _ in 0..6 {
                        if let Ok(id) = s.schedule_on(shard, delay, || {}) {
                            assert_eq!(id.worker as usize, shard);
                            batch.push(id);
                            acquired += 1;
                        }
                    }
                    std::thread::yield_now();
                    for id in batch {
                        assert!(s.cancel(id));
                    }
                }
                acquired
            }));
        }
        for (shard, h) in handles.into_iter().enumerate() {
            let count = h.join().unwrap();
            assert!(count >= 20, "shard {shard} starved under contention: acquired only {count}");
        }
        assert_eq!(svc.pending(), 0);
        let mut service = Arc::try_unwrap(svc).ok().expect("unique service Arc");
        service.shutdown();
    }

    #[test]
    fn coalescing_drains_tail_and_transitions_back_to_idle() {
        let fired = Arc::new(AtomicUsize::new(0));
        let f_cb = Arc::clone(&fired);
        let mut service = ShardedTimerService::start_with_ticket_handler(2, 2048, move |_| {
            f_cb.fetch_add(1, Ordering::Relaxed);
        });
        let now = Instant::now();
        for i in 0..700u64 {
            service.schedule_ticket_at((i as usize) & 1, now, i).unwrap();
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        while fired.load(Ordering::Acquire) < 700 {
            assert!(Instant::now() < deadline, "coalesced tail burst did not drain");
            thread::sleep(Duration::from_micros(200));
        }
        // Subsequent single timer after returning to ParkedInfinite must fire promptly.
        let (tx, rx) = mpsc::channel();
        thread::sleep(Duration::from_millis(2));
        service.schedule_on(0, Duration::ZERO, move || {
            let _ = tx.send(());
        }).unwrap();
        rx.recv_timeout(Duration::from_millis(200)).expect("idle single timer did not wake promptly");
        service.shutdown();
    }
}
