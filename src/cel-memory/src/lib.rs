//! Immutable shared binaries, move-only buffers and Actor-local arenas.
//! Neither native pointer pinning nor versioned guest drop glue is here yet.
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::mem::MaybeUninit;
use std::ops::Range;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};
use bumpalo::Bump;

/// Zero-payload-copy shared immutable byte view (`Arc<Vec<u8>>`, aligned with
/// `celc_mir::sum_layout::ByteStorage::Vector`). Wrapping an owned `Vec<u8>`
/// allocates only the 24-byte `Arc` control block without copying payload bytes.
#[derive(Clone, Debug)]
pub struct SharedBytes {
    data: Arc<Vec<u8>>,
    start: usize,
    end: usize,
}

impl SharedBytes {
    #[inline]
    pub fn new(bytes: Vec<u8>) -> Self {
        let end = bytes.len();
        Self {
            data: Arc::new(bytes),
            start: 0,
            end,
        }
    }

    #[inline]
    pub fn from_arc_vec(data: Arc<Vec<u8>>) -> Self {
        let end = data.len();
        Self {
            data,
            start: 0,
            end,
        }
    }

    #[inline]
    pub fn arc_vec(&self) -> &Arc<Vec<u8>> {
        &self.data
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.end - self.start
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.start == self.end
    }

    #[inline]
    pub fn as_slice(&self) -> &[u8] {
        &self.data[self.start..self.end]
    }

    #[inline]
    pub fn slice(&self, range: Range<usize>) -> Option<Self> {
        if range.start > range.end || range.end > self.end - self.start {
            return None;
        }
        Some(Self {
            data: Arc::clone(&self.data),
            start: self.start + range.start,
            end: self.start + range.end,
        })
    }
}

pub struct OwnedBytes(Vec<u8>);
impl OwnedBytes {
    #[inline]
    pub fn new(data: Vec<u8>) -> Self {
        Self(data)
    }
    #[inline]
    pub fn into_shared(self) -> SharedBytes {
        SharedBytes::new(self.0)
    }
    #[inline]
    pub fn into_vec(self) -> Vec<u8> {
        self.0
    }
}

pub struct ActorArena(Bump);
impl ActorArena {
    pub fn new() -> Self {
        Self(Bump::new())
    }
    pub fn alloc<T>(&self, value: T) -> &mut T {
        self.0.alloc(value)
    }
    pub fn reset(&mut self) {
        self.0.reset();
    }
    pub fn allocated_bytes(&self) -> usize {
        self.0.allocated_bytes()
    }
}
impl Default for ActorArena {
    fn default() -> Self {
        Self::new()
    }
}

struct CachedVec {
    bytes: Vec<u8>,
    /// Number of leading bytes in `bytes` guaranteed to have been initialized at least once.
    init_len: usize,
}

struct PoolState {
    // Capacity buckets make checkout O(log number_of_capacity_classes)
    // instead of linearly scanning every cached Vec.
    buffers: BTreeMap<usize, Vec<CachedVec>>,
}

struct TlsPoolSlot {
    pool_id: u64,
    owner: Weak<BufferPool>,
    entry: CachedVec,
}

struct TlsBufferCache {
    slots: Vec<TlsPoolSlot>,
}

impl TlsBufferCache {
    const MAX_SLOTS: usize = 8;

    const fn new() -> Self {
        Self { slots: Vec::new() }
    }

    fn drain_pool_to_central(&mut self, pool_id: u64, pool: &BufferPool) {
        let mut i = 0;
        let mut extracted = Vec::new();
        while i < self.slots.len() {
            if self.slots[i].pool_id == pool_id {
                extracted.push(self.slots.swap_remove(i).entry);
            } else if self.slots[i].owner.strong_count() == 0 {
                let dead = self.slots.swap_remove(i);
                drop(dead);
            } else {
                i += 1;
            }
        }
        if !extracted.is_empty() {
            let mut state = pool.state.lock().unwrap_or_else(|p| p.into_inner());
            for entry in extracted {
                let cap = entry.bytes.capacity();
                state.buffers.entry(cap).or_default().push(entry);
            }
        }
    }
}

impl Drop for TlsBufferCache {
    fn drop(&mut self) {
        for slot in self.slots.drain(..) {
            if let Some(pool) = slot.owner.upgrade() {
                let cap = slot.entry.bytes.capacity();
                let mut state = pool.state.lock().unwrap_or_else(|p| p.into_inner());
                state.buffers.entry(cap).or_default().push(slot.entry);
            }
        }
    }
}

thread_local! {
    static TLS_POOL_CACHE: RefCell<TlsBufferCache> = const { RefCell::new(TlsBufferCache::new()) };
}

static NEXT_POOL_ID: AtomicU64 = AtomicU64::new(1);

pub struct BufferPool {
    pool_id: u64,
    state: Mutex<PoolState>,
    total_cached_bytes: AtomicUsize,
    total_cached_buffers: AtomicUsize,
    max_buffer: usize,
    max_pool: usize,
}

impl BufferPool {
    pub fn new(max_buffer: usize, max_pool: usize) -> Arc<Self> {
        Arc::new(Self {
            pool_id: NEXT_POOL_ID.fetch_add(1, Ordering::Relaxed),
            state: Mutex::new(PoolState {
                buffers: BTreeMap::new(),
            }),
            total_cached_bytes: AtomicUsize::new(0),
            total_cached_buffers: AtomicUsize::new(0),
            max_buffer,
            max_pool,
        })
    }

    #[inline]
    pub fn cached_bytes(&self) -> usize {
        self.total_cached_bytes.load(Ordering::Acquire)
    }

    #[inline]
    pub fn cached_buffers(&self) -> usize {
        self.total_cached_buffers.load(Ordering::Acquire)
    }

    #[inline]
    fn try_reserve_budget(&self, capacity: usize) -> bool {
        let mut cur = self.total_cached_bytes.load(Ordering::Relaxed);
        loop {
            let Some(next) = cur.checked_add(capacity) else {
                return false;
            };
            if next > self.max_pool {
                return false;
            }
            match self.total_cached_bytes.compare_exchange_weak(
                cur,
                next,
                Ordering::AcqRel,
                Ordering::Relaxed,
            ) {
                Ok(_) => {
                    self.total_cached_buffers.fetch_add(1, Ordering::Release);
                    return true;
                }
                Err(actual) => cur = actual,
            }
        }
    }

    #[inline]
    fn release_budget(&self, capacity: usize) {
        self.total_cached_bytes.fetch_sub(capacity, Ordering::AcqRel);
        self.total_cached_buffers.fetch_sub(1, Ordering::AcqRel);
    }

    fn take_cached_entry(&self, len: usize) -> Option<CachedVec> {
        if len > 0 && self.cached_buffers() > 0 {
            let tls_hit = TLS_POOL_CACHE
                .try_with(|tls| {
                    let Ok(mut cache) = tls.try_borrow_mut() else {
                        return None;
                    };
                    // Exact-capacity fast hit avoids any Mutex acquisition on fixed-size I/O chunks.
                    if let Some(pos) = cache.slots.iter().position(|s| {
                        s.pool_id == self.pool_id && s.entry.bytes.capacity() == len
                    }) {
                        let entry = cache.slots.swap_remove(pos).entry;
                        self.release_budget(entry.bytes.capacity());
                        return Some(entry);
                    }
                    // On non-exact `len`, flush any thread-local buffers for this pool back to the
                    // central BTreeMap so global smallest-sufficient capacity bucket selection holds.
                    if cache.slots.iter().any(|s| s.pool_id == self.pool_id) {
                        cache.drain_pool_to_central(self.pool_id, self);
                    }
                    None
                })
                .ok()
                .flatten();
            if tls_hit.is_some() {
                return tls_hit;
            }
        }

        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let class = state
            .buffers
            .range(len..)
            .next()
            .map(|(&capacity, _)| capacity);
        class.map(|capacity| {
            let bucket = state
                .buffers
                .get_mut(&capacity)
                .expect("capacity class selected from existing bucket");
            let entry = bucket.pop().expect("capacity buckets are never empty");
            if bucket.is_empty() {
                state.buffers.remove(&capacity);
            }
            self.release_budget(entry.bytes.capacity());
            entry
        })
    }

    /// Checkout a zero-filled buffer of length `len` (single zeroing on checkout; no double-zeroing on drop).
    pub fn checkout(self: &Arc<Self>, len: usize) -> PooledBuffer {
        let mut bytes = self
            .take_cached_entry(len)
            .map(|e| e.bytes)
            .unwrap_or_else(|| Vec::with_capacity(len));
        // Single zeroing on checkout ensures no stale bytes are ever exposed to safe callers.
        bytes.clear();
        bytes.resize(len, 0);
        PooledBuffer {
            owner: Arc::clone(self),
            data: Some(bytes),
            init_watermark: len,
        }
    }

    /// Checkout a buffer of length `len` intended to be immediately overwritten (e.g. socket `read`).
    /// Reuses previously initialized bytes without redundant zero-filling while still zero-initializing
    /// any never-initialized tail bytes so `&mut [u8]` remains 100% sound in safe Rust.
    pub fn checkout_for_overwrite(self: &Arc<Self>, len: usize) -> PooledBuffer {
        if let Some(mut entry) = self.take_cached_entry(len) {
            let init = entry.init_len.min(entry.bytes.capacity());
            if len > init {
                let spare = entry.bytes.spare_capacity_mut();
                spare[init..len].fill(MaybeUninit::new(0));
            }
            let watermark = init.max(len);
            // SAFETY: `0..init` were previously initialized `u8` elements in this `Vec<u8>` (never
            // reallocated or dropped), and `init..len` (when `len > init`) was just initialized above;
            // `len <= entry.bytes.capacity()` is guaranteed by `take_cached_entry(len)`.
            unsafe {
                entry.bytes.set_len(len);
            }
            return PooledBuffer {
                owner: Arc::clone(self),
                data: Some(entry.bytes),
                init_watermark: watermark,
            };
        }
        let mut bytes = Vec::with_capacity(len);
        bytes.resize(len, 0);
        PooledBuffer {
            owner: Arc::clone(self),
            data: Some(bytes),
            init_watermark: len,
        }
    }
}

pub struct PooledBuffer {
    owner: Arc<BufferPool>,
    data: Option<Vec<u8>>,
    init_watermark: usize,
}

impl PooledBuffer {
    #[inline]
    pub fn as_slice(&self) -> &[u8] {
        self.data.as_deref().expect("valid pool lease")
    }
    #[inline]
    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        self.data.as_deref_mut().expect("valid pool lease")
    }
    #[inline]
    pub fn into_owned(mut self) -> OwnedBytes {
        OwnedBytes(self.data.take().expect("valid pool lease"))
    }
}

impl Drop for PooledBuffer {
    fn drop(&mut self) {
        let Some(mut data) = self.data.take() else {
            return;
        };
        let capacity = data.capacity();
        // Empty Vecs and oversize buffers are released rather than cached.
        if capacity == 0 || capacity > self.owner.max_buffer {
            return;
        }
        let init_len = self.init_watermark.max(data.len()).min(capacity);
        // P1-2: Do NOT fill(0) on drop (eliminating 2x bandwidth double-zeroing);
        // default `checkout(len)` performs the single authoritative zeroing.
        data.clear();
        if !self.owner.try_reserve_budget(capacity) {
            return;
        }
        let entry = CachedVec {
            bytes: data,
            init_len,
        };
        // Fast thread-local deposit when pool has headroom (`capacity * 4 <= max_pool`),
        // avoiding central Mutex contention on steady-state I/O chunk recycling.
        if capacity.saturating_mul(4) <= self.owner.max_pool {
            let stored_in_tls = TLS_POOL_CACHE
                .try_with(|tls| {
                    if let Ok(mut cache) = tls.try_borrow_mut() {
                        cache.slots.retain(|s| s.owner.strong_count() > 0);
                        if cache.slots.len() < TlsBufferCache::MAX_SLOTS {
                            cache.slots.push(TlsPoolSlot {
                                pool_id: self.owner.pool_id,
                                owner: Arc::downgrade(&self.owner),
                                entry: CachedVec {
                                    bytes: Vec::new(),
                                    init_len: 0,
                                },
                            });
                            return true;
                        }
                    }
                    false
                })
                .unwrap_or(false);
            if stored_in_tls {
                TLS_POOL_CACHE.with(|tls| {
                    let mut cache = tls.borrow_mut();
                    if let Some(last) = cache.slots.last_mut() {
                        last.entry = entry;
                    }
                });
                return;
            }
        }
        let mut pool = self.owner.state.lock().unwrap_or_else(|p| p.into_inner());
        pool.buffers.entry(capacity).or_default().push(entry);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn zero_capacity_leases_cannot_fill_unbounded_pool_metadata() {
        let pool = BufferPool::new(64, 0);
        for _ in 0..5000 {
            drop(pool.checkout(0));
        }
        assert_eq!(pool.cached_bytes(), 0);
        assert_eq!(pool.cached_buffers(), 0);
        // A pool with a nonzero limit must also reject empty vectors,
        // even when there is unused byte capacity.
        let other = BufferPool::new(64, 64);
        for _ in 0..5000 {
            drop(other.checkout(0));
        }
        assert_eq!(other.cached_buffers(), 0);
    }
    #[test]
    fn pool_uses_smallest_sufficient_capacity_bucket() {
        let pool = BufferPool::new(512, 1024);
        let mut small = pool.checkout(32);
        let large = pool.checkout(256);
        small.as_mut_slice()[0] = 13;
        drop(small);
        drop(large);
        assert_eq!(pool.cached_buffers(), 2);
        let best = pool.checkout(20);
        assert_eq!(best.as_slice(), &[0u8; 20]);
        assert_eq!(pool.cached_buffers(), 1);
        assert!(pool.cached_bytes() >= 256);
        drop(best);
        assert_eq!(pool.cached_buffers(), 2);
    }
    #[test]
    fn pooled_buffers_keep_constant_time_capacity_accounting() {
        let pool = BufferPool::new(256, 256);
        let first = pool.checkout(64);
        let second = pool.checkout(64);
        assert_eq!(pool.cached_buffers(), 0);
        drop(first);
        assert_eq!(pool.cached_buffers(), 1);
        let footprint = pool.cached_bytes();
        assert!((64..=256).contains(&footprint));
        drop(second);
        assert_eq!(pool.cached_bytes(), footprint * 2);
        let reused = pool.checkout(20);
        assert_eq!(pool.cached_buffers(), 1);
        assert_eq!(pool.cached_bytes(), footprint);
        assert_eq!(reused.as_slice(), &[0; 20]);
        drop(reused);
        assert_eq!(pool.cached_bytes(), footprint * 2);
        let large = pool.checkout(512);
        drop(large);
        assert_eq!(pool.cached_bytes(), footprint * 2);
    }
    #[test]
    fn slices_and_buffer_reuse() {
        let vec = vec![1u8, 2, 3];
        let orig_ptr = vec.as_ptr();
        let shared = SharedBytes::new(vec);
        // P1-2: Wrapping Vec<u8> in SharedBytes preserves the exact payload buffer (0 payload copy).
        assert_eq!(shared.as_slice().as_ptr(), orig_ptr);
        assert_eq!(shared.slice(1..3).unwrap().as_slice(), &[2, 3]);
        assert!(shared.slice(0..5).is_none());
        let pool = BufferPool::new(128, 256);
        let mut lease = pool.checkout(32);
        let buf_ptr = lease.as_slice().as_ptr();
        lease.as_mut_slice()[0] = 99;
        drop(lease);
        let zeroed = pool.checkout(32);
        assert_eq!(zeroed.as_slice()[0], 0);
        assert_eq!(zeroed.as_slice().as_ptr(), buf_ptr);
        drop(zeroed);
        let mut overwrite = pool.checkout_for_overwrite(32);
        assert_eq!(overwrite.as_slice().len(), 32);
        overwrite.as_mut_slice().fill(0xAB);
        drop(overwrite);
        assert_eq!(pool.checkout(32).as_slice(), &[0u8; 32]);
    }
}
