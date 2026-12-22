//! Lightweight one-shot completion slot (`OneShotSlot<T>` / `ReplySlot<T>`) replacing
//! `std::sync::mpsc::channel` on external and local Actor call-reply paths.
//!
//! - Inline fast-path completions (`ReplySlot::ready`) perform **zero heap allocations**
//!   and **zero mutex operations**.
//! - Queued / async completions (`ReplySlot::pair`) allocate a single small `Arc<OneShotSlot<T>>`
//!   using `AtomicU8` + `UnsafeCell<Option<T>>` + `thread::park` / `unpark`, avoiding
//!   `mpsc` channel packet/signal allocations and lock convoys.

use std::cell::UnsafeCell;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::{self, Thread};
use std::time::{Duration, Instant};

const STATE_EMPTY: u8 = 0;
const STATE_WAITING: u8 = 1;
const STATE_READY: u8 = 2;
const STATE_DISCONNECTED: u8 = 3;

pub struct OneShotSlot<T> {
    state: AtomicU8,
    taken: AtomicBool,
    produced: AtomicBool,
    waiter: Mutex<Option<Thread>>,
    value: UnsafeCell<Option<T>>,
}

// SAFETY: `value` is written at most once by the single winner of `produced.swap(true)`
// before `state` transitions to `STATE_READY` with `Release` ordering, and read/taken at
// most once by the single winner of `taken.swap(true)` after observing `STATE_READY` with
// `Acquire` ordering (or dropped in `Drop` when exclusive ownership of `OneShotSlot` is held).
unsafe impl<T: Send> Send for OneShotSlot<T> {}
unsafe impl<T: Send> Sync for OneShotSlot<T> {}

impl<T> Default for OneShotSlot<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T> OneShotSlot<T> {
    #[inline]
    pub const fn new() -> Self {
        Self {
            state: AtomicU8::new(STATE_EMPTY),
            taken: AtomicBool::new(false),
            produced: AtomicBool::new(false),
            waiter: Mutex::new(None),
            value: UnsafeCell::new(None),
        }
    }

    /// Publish the single completion value and wake any parked receiver.
    /// Returns `Err(val)` only if a value or disconnect was already published.
    #[inline]
    pub fn complete(&self, val: T) -> Result<(), T> {
        if self.produced.swap(true, Ordering::AcqRel) {
            return Err(val);
        }
        // SAFETY: We won `produced.swap(true)` before publishing `STATE_READY`.
        unsafe {
            *self.value.get() = Some(val);
        }
        let prev = self.state.swap(STATE_READY, Ordering::AcqRel);
        if prev == STATE_WAITING {
            let th = self
                .waiter
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take();
            if let Some(t) = th {
                t.unpark();
            }
        }
        Ok(())
    }

    /// Mark the sender side disconnected without a value and wake any parked receiver.
    #[inline]
    pub fn disconnect(&self) {
        if self.produced.swap(true, Ordering::AcqRel) {
            return;
        }
        let prev = self.state.swap(STATE_DISCONNECTED, Ordering::AcqRel);
        if prev == STATE_WAITING {
            let th = self
                .waiter
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take();
            if let Some(t) = th {
                t.unpark();
            }
        }
    }

    #[inline]
    pub fn try_recv(&self) -> Result<T, mpsc::TryRecvError> {
        match self.state.load(Ordering::Acquire) {
            STATE_READY => {
                if !self.taken.swap(true, Ordering::AcqRel) {
                    // SAFETY: `STATE_READY` observed with `Acquire` and we won `taken`.
                    let v = unsafe { (*self.value.get()).take() };
                    self.state.store(STATE_DISCONNECTED, Ordering::Release);
                    v.ok_or(mpsc::TryRecvError::Disconnected)
                } else {
                    Err(mpsc::TryRecvError::Disconnected)
                }
            }
            STATE_DISCONNECTED => Err(mpsc::TryRecvError::Disconnected),
            _ => Err(mpsc::TryRecvError::Empty),
        }
    }

    pub fn recv(&self) -> Result<T, mpsc::RecvError> {
        for _ in 0..32 {
            match self.try_recv() {
                Ok(v) => return Ok(v),
                Err(mpsc::TryRecvError::Disconnected) => return Err(mpsc::RecvError),
                Err(mpsc::TryRecvError::Empty) => std::hint::spin_loop(),
            }
        }
        loop {
            {
                let mut guard = self.waiter.lock().unwrap_or_else(|e| e.into_inner());
                *guard = Some(thread::current());
                match self.state.compare_exchange(
                    STATE_EMPTY,
                    STATE_WAITING,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                ) {
                    Ok(_) => {}
                    Err(STATE_WAITING) => {}
                    Err(_) => {
                        *guard = None;
                        drop(guard);
                        return self.try_recv().map_err(|_| mpsc::RecvError);
                    }
                }
            }
            if self.state.load(Ordering::Acquire) >= STATE_READY {
                return self.try_recv().map_err(|_| mpsc::RecvError);
            }
            thread::park();
            match self.try_recv() {
                Ok(v) => return Ok(v),
                Err(mpsc::TryRecvError::Disconnected) => return Err(mpsc::RecvError),
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
    }

    pub fn recv_timeout(&self, timeout: Duration) -> Result<T, mpsc::RecvTimeoutError> {
        match self.try_recv() {
            Ok(v) => return Ok(v),
            Err(mpsc::TryRecvError::Disconnected) => {
                return Err(mpsc::RecvTimeoutError::Disconnected);
            }
            Err(mpsc::TryRecvError::Empty) => {}
        }
        if timeout.is_zero() {
            return Err(mpsc::RecvTimeoutError::Timeout);
        }
        for _ in 0..32 {
            std::hint::spin_loop();
            match self.try_recv() {
                Ok(v) => return Ok(v),
                Err(mpsc::TryRecvError::Disconnected) => {
                    return Err(mpsc::RecvTimeoutError::Disconnected);
                }
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
        let deadline = Instant::now().checked_add(timeout);
        loop {
            {
                let mut guard = self.waiter.lock().unwrap_or_else(|e| e.into_inner());
                *guard = Some(thread::current());
                match self.state.compare_exchange(
                    STATE_EMPTY,
                    STATE_WAITING,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                ) {
                    Ok(_) => {}
                    Err(STATE_WAITING) => {}
                    Err(_) => {
                        *guard = None;
                        drop(guard);
                        return match self.try_recv() {
                            Ok(v) => Ok(v),
                            Err(_) => Err(mpsc::RecvTimeoutError::Disconnected),
                        };
                    }
                }
            }
            if self.state.load(Ordering::Acquire) >= STATE_READY {
                return match self.try_recv() {
                    Ok(v) => Ok(v),
                    Err(_) => Err(mpsc::RecvTimeoutError::Disconnected),
                };
            }
            let now = Instant::now();
            let rem = match deadline {
                Some(d) => d.saturating_duration_since(now),
                None => Duration::from_secs(3600),
            };
            if rem.is_zero() {
                {
                    let mut guard = self.waiter.lock().unwrap_or_else(|e| e.into_inner());
                    *guard = None;
                    let _ = self.state.compare_exchange(
                        STATE_WAITING,
                        STATE_EMPTY,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    );
                }
                return match self.try_recv() {
                    Ok(v) => Ok(v),
                    Err(mpsc::TryRecvError::Disconnected) => {
                        Err(mpsc::RecvTimeoutError::Disconnected)
                    }
                    Err(mpsc::TryRecvError::Empty) => Err(mpsc::RecvTimeoutError::Timeout),
                };
            }
            thread::park_timeout(rem);
            match self.try_recv() {
                Ok(v) => return Ok(v),
                Err(mpsc::TryRecvError::Disconnected) => {
                    return Err(mpsc::RecvTimeoutError::Disconnected);
                }
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
    }
}

impl<T> std::fmt::Debug for OneShotSlot<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OneShotSlot")
            .field("state", &self.state.load(Ordering::Relaxed))
            .finish()
    }
}

enum ReplyInner<T> {
    Inline {
        taken: AtomicBool,
        value: UnsafeCell<Option<T>>,
    },
    Async(Arc<OneShotSlot<T>>),
}

// SAFETY: `Inline.value` is initialized before construction and accessed at most once by the
// single winner of `taken.swap(true, AcqRel)` (or dropped exclusively in `Drop`).
unsafe impl<T: Send> Send for ReplyInner<T> {}
unsafe impl<T: Send> Sync for ReplyInner<T> {}

/// Drop-in zero-channel replacement for `std::sync::mpsc::Receiver<T>` on Actor call handles.
pub struct ReplySlot<T> {
    inner: ReplyInner<T>,
}

impl<T> std::fmt::Debug for ReplySlot<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ReplySlot")
    }
}

pub struct OneShotSender<T> {
    slot: Arc<OneShotSlot<T>>,
    sent: bool,
}

impl<T> OneShotSender<T> {
    #[inline]
    pub fn send(&mut self, val: T) -> Result<(), mpsc::SendError<T>> {
        self.sent = true;
        self.slot.complete(val).map_err(mpsc::SendError)
    }

    #[inline]
    pub fn send_ref(&self, val: T) -> Result<(), mpsc::SendError<T>> {
        self.slot.complete(val).map_err(mpsc::SendError)
    }
}

impl<T> Drop for OneShotSender<T> {
    fn drop(&mut self) {
        if !self.sent {
            self.slot.disconnect();
        }
    }
}

impl<T> ReplySlot<T> {
    /// Zero-allocation inline-completed reply slot.
    #[inline]
    pub fn ready(val: T) -> Self {
        Self {
            inner: ReplyInner::Inline {
                taken: AtomicBool::new(false),
                value: UnsafeCell::new(Some(val)),
            },
        }
    }

    /// Single-`Arc` sender/receiver pair for asynchronous completion.
    #[inline]
    pub fn pair() -> (OneShotSender<T>, Self) {
        let slot = Arc::new(OneShotSlot::new());
        (
            OneShotSender {
                slot: Arc::clone(&slot),
                sent: false,
            },
            Self {
                inner: ReplyInner::Async(slot),
            },
        )
    }

    #[inline]
    pub fn try_recv(&self) -> Result<T, mpsc::TryRecvError> {
        match &self.inner {
            ReplyInner::Inline { taken, value } => {
                if !taken.swap(true, Ordering::AcqRel) {
                    // SAFETY: Single winner of `taken.swap(true)`.
                    unsafe { (*value.get()).take() }.ok_or(mpsc::TryRecvError::Disconnected)
                } else {
                    Err(mpsc::TryRecvError::Disconnected)
                }
            }
            ReplyInner::Async(slot) => slot.try_recv(),
        }
    }

    #[inline]
    pub fn recv(&self) -> Result<T, mpsc::RecvError> {
        match &self.inner {
            ReplyInner::Inline { .. } => self.try_recv().map_err(|_| mpsc::RecvError),
            ReplyInner::Async(slot) => slot.recv(),
        }
    }

    #[inline]
    pub fn recv_timeout(&self, timeout: Duration) -> Result<T, mpsc::RecvTimeoutError> {
        match &self.inner {
            ReplyInner::Inline { .. } => {
                self.try_recv().map_err(|_| mpsc::RecvTimeoutError::Disconnected)
            }
            ReplyInner::Async(slot) => slot.recv_timeout(timeout),
        }
    }

    #[inline]
    pub fn iter(&self) -> ReplyIter<'_, T> {
        ReplyIter(self)
    }

    #[inline]
    pub fn try_iter(&self) -> ReplyTryIter<'_, T> {
        ReplyTryIter(self)
    }
}

pub struct ReplyIter<'a, T>(&'a ReplySlot<T>);
impl<T> Iterator for ReplyIter<'_, T> {
    type Item = T;
    fn next(&mut self) -> Option<T> {
        self.0.recv().ok()
    }
}

pub struct ReplyTryIter<'a, T>(&'a ReplySlot<T>);
impl<T> Iterator for ReplyTryIter<'_, T> {
    type Item = T;
    fn next(&mut self) -> Option<T> {
        self.0.try_recv().ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inline_ready_slot_delivers_once_without_blocking() {
        let rx = ReplySlot::ready(42u64);
        assert_eq!(rx.try_recv(), Ok(42));
        assert_eq!(rx.try_recv(), Err(mpsc::TryRecvError::Disconnected));
        assert_eq!(rx.recv(), Err(mpsc::RecvError));
    }

    #[test]
    fn async_pair_wakes_parked_receiver_and_handles_drop() {
        let (mut tx, rx) = ReplySlot::pair();
        let handle = thread::spawn(move || {
            thread::sleep(Duration::from_millis(10));
            tx.send(String::from("hello")).unwrap();
        });
        assert_eq!(rx.recv().unwrap(), "hello");
        assert_eq!(rx.try_recv(), Err(mpsc::TryRecvError::Disconnected));
        handle.join().unwrap();

        let (tx_drop, rx_drop) = ReplySlot::<u64>::pair();
        drop(tx_drop);
        assert_eq!(rx_drop.recv(), Err(mpsc::RecvError));

        let (_tx_hold, rx_timeout) = ReplySlot::<u64>::pair();
        assert_eq!(
            rx_timeout.recv_timeout(Duration::from_millis(5)),
            Err(mpsc::RecvTimeoutError::Timeout)
        );
    }
}
