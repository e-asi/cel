//! Observer readers share core-scaled sharded bounded rings; Actor workers never wait for readers.
use std::{
    collections::VecDeque,
    sync::{
        atomic::{AtomicU64, AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::Instant,
};
const CAPACITY: usize = 4096;
#[repr(align(64))]
struct CachePadded<T>(T);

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
    rows: VecDeque<TraceEvent>,
}
pub(crate) struct Trace {
    readers: AtomicUsize,
    lost: AtomicU64,
    next_seq: AtomicU64,
    per_shard_cap: usize,
    shards: Vec<CachePadded<Mutex<Ring>>>,
    origin: Instant,
}
impl Default for Trace {
    fn default() -> Self {
        let count = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4)
            .next_power_of_two()
            .clamp(4, 16);
        let per_shard_cap = CAPACITY / count;
        let shards = (0..count)
            .map(|_| CachePadded(Mutex::new(Ring::default())))
            .collect();
        Self {
            readers: 0.into(),
            lost: 0.into(),
            next_seq: 0.into(),
            per_shard_cap,
            shards,
            origin: Instant::now(),
        }
    }
}
impl Trace {
    #[inline]
    pub(crate) fn is_enabled(&self) -> bool {
        self.readers.load(Ordering::Relaxed) != 0
    }
    /// Records a trace event without blocking Actor workers. Under high contention or ring
    /// wraparound, events may be dropped and counted in `self.lost`, which is exposed to
    /// readers via `TraceSession::page` / `TraceSession::page_filtered`.
    #[inline]
    pub(crate) fn record(&self, actor: u64, event: &'static str, handler: Option<u32>) {
        if self.readers.load(Ordering::Relaxed) == 0 {
            return;
        }
        let seq = self.next_seq.fetch_add(1, Ordering::Relaxed) + 1;
        let mask = self.shards.len() - 1;
        let primary = (seq as usize) & mask;
        let guard = match self.shards[primary].0.try_lock() {
            Ok(g) => g,
            Err(_) => match self.shards[(primary + 1) & mask].0.try_lock() {
                Ok(g) => g,
                Err(_) => {
                    self.lost.fetch_add(1, Ordering::Relaxed);
                    return;
                }
            },
        };
        let mut ring = guard;
        if self.readers.load(Ordering::Relaxed) == 0 {
            return;
        }
        if ring.rows.len() == self.per_shard_cap {
            ring.rows.pop_front();
            self.lost.fetch_add(1, Ordering::Relaxed);
        }
        ring.rows.push_back(TraceEvent {
            seq,
            micros: self.origin.elapsed().as_micros() as u64,
            actor,
            event,
            handler,
        });
    }
    pub(super) fn subscribe(self: &Arc<Self>) -> TraceSession {
        if self.readers.fetch_add(1, Ordering::AcqRel) == 0 {
            for shard in &self.shards {
                let mut ring = shard.0.lock().unwrap_or_else(|e| e.into_inner());
                ring.rows.clear();
                ring.rows.reserve(self.per_shard_cap);
            }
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
        let cap = limit.min(65);
        let mut rows: Vec<TraceEvent> = Vec::with_capacity(cap.saturating_mul(2));
        let mut sampled_shards = 0usize;
        for shard in &self.0.shards {
            let mut guard = None;
            for attempt in 0..3 {
                if let Ok(g) = shard.0.try_lock() {
                    guard = Some(g);
                    break;
                }
                if attempt == 0 {
                    std::hint::spin_loop();
                } else {
                    std::thread::yield_now();
                }
            }
            let Some(ring) = guard else { continue; };
            sampled_shards += 1;
            rows.extend(
                ring.rows
                    .iter()
                    .rev()
                    .filter(|e| {
                        before.is_none_or(|n| e.seq < n)
                            && actor.is_none_or(|id| e.actor == id)
                            && event.is_none_or(|ev| e.event == ev)
                    })
                    .take(cap)
                    .copied(),
            );
        }
        if sampled_shards == 0 { return None; }
        rows.sort_unstable_by_key(|r| std::cmp::Reverse(r.seq));
        rows.truncate(cap);
        Some((rows, self.0.lost.load(Ordering::Relaxed)))
    }
}

impl Drop for TraceSession {
    fn drop(&mut self) {
        self.0.readers.fetch_sub(1, Ordering::AcqRel);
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

    #[test]
    fn observer_trace_sharded_concurrent_writers_respect_exact_capacity() {
        let trace = Arc::new(Trace::default());
        let sub = trace.subscribe();
        let threads = 4usize;
        let per_thread = (CAPACITY / threads) + 32;
        std::thread::scope(|scope| {
            for t in 0..threads {
                let tr = Arc::clone(&trace);
                scope.spawn(move || {
                    for i in 0..per_thread {
                        tr.record((t as u64) + 1, "send", Some((i % 7) as u32));
                    }
                });
            }
        });
        let total_written = threads * per_thread;
        let mut collected = Vec::new();
        let mut before = None;
        let mut reported_lost = None;
        loop {
            let (page, lost) = sub.page(before, None, 256).unwrap();
            if reported_lost.is_none() {
                reported_lost = Some(lost);
            }
            if page.is_empty() { break; }
            before = Some(page.last().unwrap().seq);
            collected.extend(page);
        }
        let lost = reported_lost.unwrap();
        assert_eq!(
            collected.len() as u64 + lost,
            total_written as u64,
            "retained + lost must equal total_written under sharded non-blocking try_lock"
        );
        assert!(collected.len() <= CAPACITY && !collected.is_empty());
        assert!(collected.windows(2).all(|w| w[0].seq > w[1].seq));
    }
}
