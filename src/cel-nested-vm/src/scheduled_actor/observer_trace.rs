//! Observer readers share a bounded ring; Actor workers never wait for readers.
use std::{
    collections::VecDeque,
    sync::{
        atomic::{AtomicU64, AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::Instant,
};
const CAPACITY: usize = 4096;
#[derive(Clone, Copy)]
pub struct TraceEvent {
    pub seq: u64,
    pub micros: u64,
    pub actor: u64,
    pub event: &'static str,
    pub handler: Option<u32>,
}
#[derive(Default)]
struct Ring {
    next: u64,
    rows: VecDeque<TraceEvent>,
}
pub(crate) struct Trace {
    readers: AtomicUsize,
    lost: AtomicU64,
    ring: Mutex<Ring>,
    origin: Instant,
}
impl Default for Trace {
    fn default() -> Self {
        Self {
            readers: 0.into(),
            lost: 0.into(),
            ring: Default::default(),
            origin: Instant::now(),
        }
    }
}
impl Trace {
    #[inline]
    pub(crate) fn is_enabled(&self) -> bool {
        self.readers.load(Ordering::Relaxed) != 0
    }
    #[inline]
    pub(crate) fn record(&self, actor: u64, event: &'static str, handler: Option<u32>) {
        if self.readers.load(Ordering::Relaxed) == 0 {
            return;
        }
        let Ok(mut ring) = self.ring.try_lock() else {
            self.lost.fetch_add(1, Ordering::Relaxed);
            return;
        };
        if self.readers.load(Ordering::Relaxed) == 0 {
            return;
        }
        if ring.rows.len() == CAPACITY {
            ring.rows.pop_front();
            self.lost.fetch_add(1, Ordering::Relaxed);
        }
        ring.next += 1;
        let seq = ring.next;
        ring.rows.push_back(TraceEvent {
            seq,
            micros: self.origin.elapsed().as_micros() as u64,
            actor,
            event,
            handler,
        });
    }
    pub(super) fn subscribe(self: &Arc<Self>) -> TraceSession {
        let mut ring = self.ring.lock().unwrap_or_else(|e| e.into_inner());
        if self.readers.fetch_add(1, Ordering::Relaxed) == 0 {
            ring.rows.clear();
            ring.rows.reserve(CAPACITY);
            self.lost.store(0, Ordering::Relaxed);
        }
        TraceSession(self.clone())
    }
}
pub struct TraceSession(Arc<Trace>);
impl TraceSession {
    pub fn page(
        &self,
        before: Option<u64>,
        actor: Option<u64>,
        limit: usize,
    ) -> Option<(Vec<TraceEvent>, u64)> {
        self.page_filtered(before, actor, None, limit)
    }
    pub fn page_filtered(
        &self,
        before: Option<u64>,
        actor: Option<u64>,
        event: Option<&str>,
        limit: usize,
    ) -> Option<(Vec<TraceEvent>, u64)> {
        let ring = self.0.ring.try_lock().ok()?;
        let rows = ring
            .rows
            .iter()
            .rev()
            .filter(|e| {
                before.is_none_or(|n| e.seq < n)
                    && actor.is_none_or(|id| e.actor == id)
                    && event.is_none_or(|ev| e.event == ev)
            })
            .take(limit.min(65))
            .copied()
            .collect();
        Some((rows, self.0.lost.load(Ordering::Relaxed)))
    }
}

impl Drop for TraceSession {
    fn drop(&mut self) {
        self.0.readers.fetch_sub(1, Ordering::Relaxed);
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multiple_observer_clients_share_bounded_capture_until_the_last_disconnect() {
        let trace = Arc::new(Trace::default());
        let first = trace.subscribe();
        let second = trace.subscribe();
        for i in 0..CAPACITY + 8 {
            trace.record((i % 2) as u64, "send", Some(1));
        }
        drop(first);
        let (page, lost) = second.page(None, Some(1), 48).unwrap();
        assert_eq!(page.len(), 48);
        assert_eq!(lost, 8);
        assert!(page.windows(2).all(|w| w[0].seq > w[1].seq));
        assert!(page.iter().all(|r| r.actor == 1));
        let before = page.last().unwrap().seq;
        assert!(second
            .page(Some(before), Some(1), 48)
            .unwrap()
            .0
            .iter()
            .all(|r| r.seq < before));
        drop(second);
        trace.record(1, "exit", None);
        let fresh = trace.subscribe();
        assert!(fresh.page(None, None, 48).unwrap().0.is_empty());
    }
}
