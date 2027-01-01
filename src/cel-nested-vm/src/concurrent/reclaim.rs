//! One lazily started destructor thread per Actor group. Each queued or
//! running table holds an existing resource slot and both of its group
//! reservations. The sender never waits for a queue slot on an Actor worker.
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use cel_table::bag::BagTable;
use cel_table::cache::CacheTable;
use cel_table::zset::ZSetTable;
use cel_table::ordered_set::OrderedSetTable;
use cel_table::ets::{EtsBag, EtsDuplicateBag, EtsOrderedSet, EtsSet};
use cel_table::snapshots::SnapshotTable;

const INLINE_BUCKETS: usize = 128;
const INLINE_BYTES: usize = 16 * 1024;
// Even an empty table owns shard and revision arrays. Bound the number of
// these allocations an Actor worker destroys during a single owner exit.
const INLINE_TABLES: usize = 4;

#[allow(clippy::large_enum_variant)]
pub(super) enum ManagedTable {
    Set(SnapshotTable),
    OrderedSet(OrderedSetTable),
    Bag(BagTable),
    DuplicateBag(BagTable),
    ZSet(ZSetTable),
    Cache(CacheTable),
    EtsSet(EtsSet),
    EtsOrderedSet(EtsOrderedSet),
    EtsBag(EtsBag),
    EtsDuplicateBag(EtsDuplicateBag),
}

impl ManagedTable {
    pub(super) fn module(&self) -> &'static str {
        match self {
            Self::Set(_) => "table",
            Self::OrderedSet(_) => "ordered_set_table",
            Self::Bag(_) => "bag_table",
            Self::DuplicateBag(_) => "duplicate_bag_table",
            Self::ZSet(_) => "zset_table",
            Self::Cache(_) => "cache_table",
            Self::EtsSet(_) | Self::EtsOrderedSet(_) | Self::EtsBag(_) | Self::EtsDuplicateBag(_) => "ets",
        }
    }

    pub(super) fn live_usage(&self) -> (usize, usize) {
        match self {
            Self::Set(t) => (t.len(), t.used_bytes()),
            Self::OrderedSet(t) => (t.len(), t.used_bytes()),
            Self::Bag(t) | Self::DuplicateBag(t) => (t.len(), t.used_bytes()),
            Self::ZSet(t) => (t.len(), t.used_bytes()),
            Self::Cache(t) => (t.len(), t.used_bytes()),
            Self::EtsSet(t) => (t.len(), t.approx_bytes()),
            Self::EtsOrderedSet(t) => (t.len(), t.approx_bytes()),
            Self::EtsBag(t) => (t.len(), t.approx_bytes()),
            Self::EtsDuplicateBag(t) => (t.len(), t.approx_bytes()),
        }
    }

    pub(super) fn estimated_overhead_bytes(&self) -> usize {
        let (entries, _) = self.live_usage();
        let per_entry = match self {
            Self::Set(_) => 64,
            Self::OrderedSet(_) => 72,
            Self::Bag(_) | Self::DuplicateBag(_) => 48,
            Self::ZSet(_) => 96,
            Self::Cache(_) => 80,
            Self::EtsSet(_) | Self::EtsOrderedSet(_) | Self::EtsBag(_) | Self::EtsDuplicateBag(_) => 48,
        };
        4096usize.saturating_add(entries.saturating_mul(per_entry))
    }

    pub(super) fn limits(&self) -> (usize, usize) {
        match self {
            Self::Set(t) => t.limits(),
            Self::OrderedSet(t) => t.limits(),
            Self::Bag(t) | Self::DuplicateBag(t) => t.limits(),
            Self::ZSet(t) => t.limits(),
            Self::Cache(t) => t.limits(),
            Self::EtsSet(_) | Self::EtsOrderedSet(_) | Self::EtsBag(_) | Self::EtsDuplicateBag(_) => (usize::MAX, usize::MAX),
        }
    }

    pub(super) fn reservations(&self) -> (usize, usize) {
        match self.limits() {
            (usize::MAX, usize::MAX) => (0, 0),
            limits => limits,
        }
    }

    pub(super) fn reclamation_size(&mut self) -> (usize, usize) {
        match self {
            Self::Set(t) => t.reclamation_size(),
            Self::OrderedSet(t) => t.reclamation_size(),
            Self::Bag(t) | Self::DuplicateBag(t) => t.reclamation_size(),
            Self::ZSet(t) => t.reclamation_size(),
            Self::Cache(t) => t.reclamation_size(),
            Self::EtsSet(t) => (t.len(), t.approx_bytes()),
            Self::EtsOrderedSet(t) => (t.len(), t.approx_bytes()),
            Self::EtsBag(t) => (t.len(), t.approx_bytes()),
            Self::EtsDuplicateBag(t) => (t.len(), t.approx_bytes()),
        }
    }
}

pub(super) fn prepare_for(table: &ManagedTable) -> bool {
    let (rows, bytes) = table.limits();
    rows > 8 || bytes > INLINE_BYTES
}

pub(super) enum Tables {
    One(Box<ManagedTable>),
    Batch(Vec<ManagedTable>),
}

impl Tables {
    pub(super) fn offload(&mut self) -> bool {
        let tables = match self {
            Self::One(table) => std::slice::from_mut(table.as_mut()),
            Self::Batch(tables) => tables.as_mut_slice(),
        };
        if tables.len() > INLINE_TABLES {
            return true;
        }
        if matches!(tables, [one] if !prepare_for(one)) {
            return false;
        }
        let (mut buckets, mut bytes) = (0, 0);
        tables.iter_mut().any(|table| {
            let (slots, size) = table.reclamation_size();
            buckets += slots;
            bytes += size;
            buckets > INLINE_BUCKETS || bytes > INLINE_BYTES
        })
    }

    pub(super) fn table_count(&self) -> usize {
        match self {
            Self::One(_) => 1,
            Self::Batch(tables) => tables.len(),
        }
    }

    // Return credits only after the last contained value has been destroyed.
    pub(super) fn destroy(self) -> (usize, (u128, u128)) {
        match self {
            Self::One(table) => { let (rows, bytes) = table.reservations(); (1, (rows as u128, bytes as u128)) },
            Self::Batch(tables) => {
                let mut rows = 0;
                let mut bytes = 0;
                let count = tables.len();
                for table in tables {
                    let limits = table.reservations();
                    rows += limits.0 as u128;
                    bytes += limits.1 as u128;
                }
                (count, (rows, bytes))
            }
        }
    }
}

pub(super) enum ReclaimWork {
    Tables(Tables),
    /// Large cleared table storage dropped asynchronously off Actor worker threads (`AUD-05`).
    Detached(Vec<Box<dyn std::any::Any + Send>>),
}

pub(super) const INLINE_DETACHED_ENTRIES: usize = INLINE_BUCKETS;

struct ReclaimQueue {
    items: std::collections::VecDeque<ReclaimWork>,
    closed: bool,
}

#[derive(Default)]
enum Worker {
    #[default]
    Dormant,
    Running(Arc<(Mutex<ReclaimQueue>, std::sync::Condvar)>, Vec<JoinHandle<()>>),
    Finished,
}

/// W3-01: Multi-worker background reclaimer without the single-slot `detached_busy` bottleneck.
const RECLAIM_WORKERS: usize = 2;
const MAX_QUEUED_DETACHED: usize = 256;

#[derive(Default)]
pub(super) struct Reclaimer {
    worker: Mutex<Worker>,
    pending_tables: Arc<AtomicUsize>,
    queued_detached: Arc<AtomicUsize>,
}

impl Reclaimer {
    pub(super) fn pending_tables(&self) -> usize {
        self.pending_tables.load(Ordering::Relaxed)
    }

    // Prewarm before admitting an individually large table, or start lazily
    // when an owner first retires a group of collectively large small tables.
    pub(super) fn prepare(
        &self,
        release: impl Fn(usize, (u128, u128)) + Send + 'static,
    ) -> Result<(), String> {
        let mut worker = self.worker.lock().unwrap_or_else(|p| p.into_inner());
        match *worker {
            Worker::Running(..) => return Ok(()),
            Worker::Finished => return Err("shared table service closed".into()),
            Worker::Dormant => {}
        }
        let shared = Arc::new((
            Mutex::new(ReclaimQueue {
                items: std::collections::VecDeque::new(),
                closed: false,
            }),
            std::sync::Condvar::new(),
        ));
        let release = Arc::new(Mutex::new(release));
        let worker_count = (cel_memory::topology::scheduler_count() / 4).max(RECLAIM_WORKERS);
        let mut threads = Vec::with_capacity(worker_count);
        for idx in 0..worker_count {
            let shared_w = Arc::clone(&shared);
            let pending = Arc::clone(&self.pending_tables);
            let queued_det = Arc::clone(&self.queued_detached);
            let rel = Arc::clone(&release);
            let thread = thread::Builder::new()
                .name(format!("cel-table-reclaim-{idx}"))
                .stack_size(cel_memory::topology::AUX_THREAD_STACK_BYTES)
                .spawn(move || {
                    loop {
                        let work = {
                            let mut q = shared_w.0.lock().unwrap_or_else(|p| p.into_inner());
                            loop {
                                if let Some(item) = q.items.pop_front() {
                                    break Some(item);
                                }
                                if q.closed {
                                    break None;
                                }
                                q = shared_w.1.wait(q).unwrap_or_else(|p| p.into_inner());
                            }
                        };
                        let Some(work) = work else { break };
                        match work {
                            ReclaimWork::Tables(tables) => {
                                let (count, limits) = tables.destroy();
                                pending.fetch_sub(count, Ordering::Relaxed);
                                (rel.lock().unwrap_or_else(|p| p.into_inner()))(count, limits);
                            }
                            ReclaimWork::Detached(payloads) => {
                                drop(payloads);
                                queued_det.fetch_sub(1, Ordering::Release);
                            }
                        }
                    }
                })
                .map_err(|e| format!("shared table reclamation thread: {e}"))?;
            threads.push(thread);
        }
        *worker = Worker::Running(shared, threads);
        Ok(())
    }

    pub(super) fn submit(&self, tables: Tables) -> Result<(), Tables> {
        let worker = self.worker.lock().unwrap_or_else(|p| p.into_inner());
        match &*worker {
            Worker::Running(shared, _) => {
                let count = tables.table_count();
                self.pending_tables.fetch_add(count, Ordering::Relaxed);
                let mut q = shared.0.lock().unwrap_or_else(|p| p.into_inner());
                if q.closed {
                    self.pending_tables.fetch_sub(count, Ordering::Relaxed);
                    return Err(tables);
                }
                q.items.push_back(ReclaimWork::Tables(tables));
                shared.1.notify_one();
                Ok(())
            }
            Worker::Dormant | Worker::Finished => Err(tables),
        }
    }

    /// Offload detached bulk storage (`clear_detached`) to the background destructor pool (W3-01).
    /// Falls back to synchronous drop only if the pool is dormant, shutting down, or saturated.
    pub(super) fn submit_detached(&self, payloads: Vec<Box<dyn std::any::Any + Send>>) {
        if payloads.is_empty() {
            return;
        }
        let fallback = {
            let worker = self.worker.lock().unwrap_or_else(|p| p.into_inner());
            match &*worker {
                Worker::Running(shared, _)
                    if self.queued_detached.load(Ordering::Relaxed) < MAX_QUEUED_DETACHED =>
                {
                    self.queued_detached.fetch_add(1, Ordering::Relaxed);
                    let mut q = shared.0.lock().unwrap_or_else(|p| p.into_inner());
                    if q.closed {
                        self.queued_detached.fetch_sub(1, Ordering::Release);
                        Some(ReclaimWork::Detached(payloads))
                    } else {
                        q.items.push_back(ReclaimWork::Detached(payloads));
                        shared.1.notify_one();
                        None
                    }
                }
                _ => Some(ReclaimWork::Detached(payloads)),
            }
        };
        drop(fallback);
    }

    pub(super) fn finish(&self) {
        let previous = {
            let mut worker = self.worker.lock().unwrap_or_else(|p| p.into_inner());
            std::mem::replace(&mut *worker, Worker::Finished)
        };
        if let Worker::Running(shared, threads) = previous {
            {
                let mut q = shared.0.lock().unwrap_or_else(|p| p.into_inner());
                q.closed = true;
            }
            shared.1.notify_all();
            for thread in threads {
                let _ = thread.join();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct DropCounter(Arc<AtomicUsize>);
    impl Drop for DropCounter {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    #[test]
    fn reclaimer_multi_worker_clear_and_detached_drain() {
        let reclaimer = Reclaimer::default();
        let released_tables = Arc::new(AtomicUsize::new(0));
        let released_rows = Arc::new(AtomicUsize::new(0));
        let released_bytes = Arc::new(AtomicUsize::new(0));
        let rt = Arc::clone(&released_tables);
        let rr = Arc::clone(&released_rows);
        let rb = Arc::clone(&released_bytes);

        reclaimer
            .prepare(move |count, (rows, bytes)| {
                rt.fetch_add(count, Ordering::Relaxed);
                rr.fetch_add(rows as usize, Ordering::Relaxed);
                rb.fetch_add(bytes as usize, Ordering::Relaxed);
            })
            .unwrap();

        // Verify the background pool actually spawned multiple worker threads (>= RECLAIM_WORKERS).
        {
            let guard = reclaimer.worker.lock().unwrap_or_else(|e| e.into_inner());
            match &*guard {
                Worker::Running(_, threads) => {
                    assert!(threads.len() >= RECLAIM_WORKERS && threads.len() > 1, "expected multi-worker pool (>1), got {}", threads.len());
                }
                _ => panic!("expected Worker::Running after prepare()"),
            }
        }

        // Submit 16 tables + 32 detached payloads concurrently to the multi-worker pool.
        for _ in 0..16 {
            let tbl = ManagedTable::Set(SnapshotTable::new(1, 16, 1024));
            assert!(reclaimer.submit(Tables::One(Box::new(tbl))).is_ok());
        }
        let dropped_detached = Arc::new(AtomicUsize::new(0));
        for _ in 0..32 {
            let payload: Box<dyn std::any::Any + Send> = Box::new(DropCounter(Arc::clone(&dropped_detached)));
            reclaimer.submit_detached(vec![payload]);
        }

        // finish() drains all queued work and joins every worker thread.
        reclaimer.finish();
        assert_eq!(reclaimer.pending_tables(), 0);
        assert_eq!(reclaimer.queued_detached.load(Ordering::Acquire), 0);
        assert_eq!(released_tables.load(Ordering::Acquire), 16);
        assert_eq!(released_rows.load(Ordering::Acquire), 16 * 16);
        assert_eq!(released_bytes.load(Ordering::Acquire), 16 * 1024);
        assert_eq!(dropped_detached.load(Ordering::Acquire), 32);

        // Submitting after finish() returns Err cleanly without leaking or panicking.
        let late = ManagedTable::Set(SnapshotTable::new(1, 8, 256));
        assert!(reclaimer.submit(Tables::One(Box::new(late))).is_err());
    }
}
