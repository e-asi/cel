//! Sharded correlation slot registry (#38): 64 `CachePadded` shards + nonblocking stackless
//! waker callback support so async continuations never block an OS thread on `Condvar`.
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant};
use cel_runtime::ActorId;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

const RPC_SHARDS: usize = 64;

#[repr(align(64))]
struct AlignedShard<T>(Mutex<HashMap<RequestId, Weak<Slot<T>>>>);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct RequestId {
    pub owner: ActorId,
    pub sequence: u64,
}

impl RequestId {
    #[inline(always)]
    fn shard_index(&self) -> usize {
        let mixed = self
            .sequence
            .wrapping_mul(0x9e37_79b9_7f4a_7c15)
            .wrapping_add(self.owner.slot);
        ((mixed >> 32) as usize ^ (mixed as usize)) & (RPC_SHARDS - 1)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Capacity,
    Timeout,
    Cancelled,
    AlreadyCompleted,
}

enum SlotState<T> {
    Pending {
        async_waker: Option<Box<dyn FnOnce() + Send + 'static>>,
    },
    Completed(Option<T>),
    TimedOut,
    Cancelled,
}

struct Slot<T> {
    state: Mutex<SlotState<T>>,
    /// Lazily notified only if a blocking caller actually enters `wait()`.
    wake: Condvar,
}

struct Inner<T> {
    shards: Box<[AlignedShard<T>]>,
    live_count: AtomicUsize,
    next: AtomicU64,
    capacity: usize,
}

impl<T> Inner<T> {
    #[inline]
    fn remove_from_shard(&self, id: RequestId) -> Option<Weak<Slot<T>>> {
        let removed = lock(&self.shards[id.shard_index()].0).remove(&id);
        if removed.is_some() {
            self.live_count.fetch_sub(1, Ordering::AcqRel);
        }
        removed
    }
}

pub struct RpcTable<T> {
    inner: Arc<Inner<T>>,
}

impl<T> Clone for RpcTable<T> {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

pub struct Request<T> {
    id: RequestId,
    slot: Arc<Slot<T>>,
    table: Weak<Inner<T>>,
}

impl<T> RpcTable<T> {
    pub fn new(capacity: usize) -> Self {
        let shards = (0..RPC_SHARDS)
            .map(|_| AlignedShard(Mutex::new(HashMap::new())))
            .collect::<Vec<_>>()
            .into_boxed_slice();
        Self {
            inner: Arc::new(Inner {
                shards,
                live_count: AtomicUsize::new(0),
                next: AtomicU64::new(1),
                capacity,
            }),
        }
    }

    pub fn begin(&self, owner: ActorId) -> Result<Request<T>, Error> {
        let mut cur = self.inner.live_count.load(Ordering::Acquire);
        loop {
            if cur >= self.inner.capacity {
                return Err(Error::Capacity);
            }
            match self.inner.live_count.compare_exchange_weak(
                cur,
                cur + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => break,
                Err(actual) => cur = actual,
            }
        }
        let id = RequestId {
            owner,
            sequence: self.inner.next.fetch_add(1, Ordering::Relaxed),
        };
        let slot = Arc::new(Slot {
            state: Mutex::new(SlotState::Pending { async_waker: None }),
            wake: Condvar::new(),
        });
        lock(&self.inner.shards[id.shard_index()].0).insert(id, Arc::downgrade(&slot));
        Ok(Request {
            id,
            slot,
            table: Arc::downgrade(&self.inner),
        })
    }

    /// Return true only when completion wins the timeout/cancel race.
    pub fn complete(&self, id: RequestId, value: T) -> bool {
        let Some(weak) = self.inner.remove_from_shard(id) else {
            return false;
        };
        let Some(slot) = weak.upgrade() else {
            return false;
        };
        let waker = {
            let mut state = lock(&slot.state);
            let SlotState::Pending { async_waker } = &mut *state else {
                return false;
            };
            let waker = async_waker.take();
            *state = SlotState::Completed(Some(value));
            slot.wake.notify_one();
            waker
        };
        if let Some(w) = waker {
            w();
        }
        true
    }

    #[inline]
    pub fn pending_count(&self) -> usize {
        self.inner.live_count.load(Ordering::Acquire)
    }
}

impl<T> Request<T> {
    pub fn id(&self) -> RequestId {
        self.id
    }

    fn unlink(&self) {
        if let Some(table) = self.table.upgrade() {
            table.remove_from_shard(self.id);
        }
    }

    /// Nonblocking poll for cooperative / stackless scheduler integration (#38).
    pub fn try_poll(&mut self) -> Result<Option<T>, Error> {
        let mut state = lock(&self.slot.state);
        match &mut *state {
            SlotState::Completed(value) => value.take().map(Some).ok_or(Error::AlreadyCompleted),
            SlotState::TimedOut => Err(Error::Timeout),
            SlotState::Cancelled => Err(Error::Cancelled),
            SlotState::Pending { .. } => Ok(None),
        }
    }

    /// Register a nonblocking continuation waker callback invoked immediately upon `complete()`
    /// (or immediately on registration if already completed).
    pub fn register_waker(&self, waker: impl FnOnce() + Send + 'static) {
        let immediate = {
            let mut state = lock(&self.slot.state);
            match &mut *state {
                SlotState::Pending { async_waker } => {
                    *async_waker = Some(Box::new(waker));
                    None
                }
                _ => Some(waker),
            }
        };
        if let Some(w) = immediate {
            w();
        }
    }

    /// Blocking wait: do not call from a cooperative scheduler worker.
    pub fn wait(self, timeout: Duration) -> Result<T, Error> {
        let deadline = Instant::now().checked_add(timeout).ok_or(Error::Timeout)?;
        let mut state = lock(&self.slot.state);
        loop {
            match &mut *state {
                SlotState::Completed(value) => return value.take().ok_or(Error::AlreadyCompleted),
                SlotState::TimedOut => return Err(Error::Timeout),
                SlotState::Cancelled => return Err(Error::Cancelled),
                SlotState::Pending { .. } => {
                    let now = Instant::now();
                    if now >= deadline {
                        *state = SlotState::TimedOut;
                        drop(state);
                        self.unlink();
                        return Err(Error::Timeout);
                    }
                    state = self
                        .slot
                        .wake
                        .wait_timeout(state, deadline.duration_since(now))
                        .unwrap_or_else(|err| err.into_inner())
                        .0;
                }
            }
        }
    }

    pub fn cancel(self) -> bool {
        let mut state = lock(&self.slot.state);
        let cancelled = matches!(*state, SlotState::Pending { .. });
        if cancelled {
            *state = SlotState::Cancelled;
            self.slot.wake.notify_one();
        }
        drop(state);
        self.unlink();
        cancelled
    }
}

impl<T> Drop for Request<T> {
    fn drop(&mut self) {
        let mut state = lock(&self.slot.state);
        if matches!(*state, SlotState::Pending { .. }) {
            *state = SlotState::Cancelled;
            self.slot.wake.notify_one();
        }
        drop(state);
        self.unlink();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;
    use std::thread;
    fn owner() -> ActorId {
        ActorId {
            slot: 2,
            generation: 3,
        }
    }
    #[test]
    fn direct_completion_and_late_reply() {
        let table = RpcTable::new(1);
        let req = table.begin(owner()).unwrap();
        let id = req.id();
        assert_eq!(table.pending_count(), 1);
        assert!(table.complete(id, 42));
        assert_eq!(req.wait(Duration::from_millis(10)), Ok(42));
        assert_eq!(table.pending_count(), 0);
        assert!(!table.complete(id, 4));
    }
    #[test]
    fn timeout_cancel_races_and_async_waker() {
        let table = RpcTable::<u64>::new(10);
        let request = table.begin(owner()).unwrap();
        let id = request.id();
        assert_eq!(request.wait(Duration::from_millis(1)), Err(Error::Timeout));
        assert!(!table.complete(id, 10));

        let mut async_req = table.begin(owner()).unwrap();
        let aid = async_req.id();
        let woken = Arc::new(AtomicBool::new(false));
        let woken2 = Arc::clone(&woken);
        async_req.register_waker(move || {
            woken2.store(true, Ordering::Release);
        });
        assert_eq!(async_req.try_poll(), Ok(None));
        assert!(table.complete(aid, 77));
        assert!(woken.load(Ordering::Acquire));
        assert_eq!(async_req.try_poll(), Ok(Some(77)));

        let req = table.begin(owner()).unwrap();
        let id = req.id();
        let send = table.clone();
        let join = thread::spawn(move || send.complete(id, 9));
        let result = req.wait(Duration::from_secs(1));
        assert_eq!(result, Ok(9));
        assert!(join.join().unwrap());
    }
}
