//! High-performance Redis-style sharded cache table (`CacheTable`) with
//! monotonic millisecond TTL expiration and O(1) sampled approximate LRU eviction.
//!
//! Kept strictly separate from the four lean Erlang ETS tables so ETS hot paths
//! remain unaffected.
//!
//! Concurrency & safety invariants (P0-03 / P0-04 / P0-05 / P1-14 / P1-15 / P2-05 / P2-06):
//! - Strict chunked atomic quota reservation (`ChunkedQuota` + per-shard `ShardLease`)
//!   guarantees concurrent writers across shards never exceed `max_entries` or `max_bytes`.
//! - A dense indexed map provides constant-time sampling and swap removal with a single owned key
//!   and single-hash `RawEntryApiV1` lookup/mutation.
//! - `clear()` drains each shard independently, subtracts only that shard's removed entries/bytes,
//!   and drops drained entries outside the shard lock (no global `store(0)` race or underflow).
//! - Cross-shard eviction re-checks the target key after re-acquiring the shard lock.
//! - `get()` uses read-lock-only `fetch_max` on `last_access_ms` (monotonic, zero regression).
//! - `evict_expired()` enforces a bounded scan budget per call via rotating shard cursor.

use crate::fast_hash::FastBuildHasher;
use crate::small_bytes::SmallBytes;
use crate::snapshots::Error;
use crate::{
    ChunkedQuota, ShardLease, ShardLive, BYTE_LEASE_CHUNK, ROW_LEASE_CHUNK,
};
use indexmap::map::raw_entry_v1::RawEntryMut;
use indexmap::map::RawEntryApiV1;
use indexmap::IndexMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
#[cfg(not(all(target_os = "linux", target_pointer_width = "64")))]
use std::time::Instant;

#[cfg(all(target_os = "linux", target_pointer_width = "64"))]
#[inline]
fn monotonic_coarse_ms() -> u64 {
    #[repr(C)]
    struct Timespec {
        tv_sec: i64,
        tv_nsec: i64,
    }
    const CLOCK_MONOTONIC_COARSE: i32 = 6;
    extern "C" {
        fn clock_gettime(clk_id: i32, tp: *mut Timespec) -> i32;
    }
    let mut ts = Timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `ts` is a valid stack-allocated `timespec` for 64-bit Linux ABI.
    let rc = unsafe { clock_gettime(CLOCK_MONOTONIC_COARSE, &mut ts) };
    debug_assert_eq!(rc, 0);
    (ts.tv_sec as u64)
        .saturating_mul(1_000)
        .saturating_add((ts.tv_nsec as u64) / 1_000_000)
}

const SAMPLE_K: usize = 8;


#[repr(align(64))]
struct CachePadded<T>(T);

struct CacheEntry {
    value: SmallBytes,
    /// Monotonic milliseconds since `CacheTable::epoch`. `0` means no expiration.
    expires_at_ms: u64,
    /// Monotonic last-access timestamp (updated via `fetch_max` under read lock).
    last_access_ms: AtomicU64,
}

impl CacheEntry {
    #[inline]
    fn is_expired(&self, now_ms: u64) -> bool {
        self.expires_at_ms != 0 && now_ms >= self.expires_at_ms
    }
}

struct CacheShard {
    entries: IndexMap<SmallBytes, CacheEntry, FastBuildHasher>,
    payload_bytes: usize,
    expire_cursor: usize,
    rng_state: u64,
    row_lease: ShardLease,
    byte_lease: ShardLease,
}

impl CacheShard {
    fn new(hasher: FastBuildHasher, seed: u64) -> Self {
        Self {
            entries: IndexMap::with_hasher(hasher),
            payload_bytes: 0,
            expire_cursor: 0,
            rng_state: seed | 1,
            row_lease: ShardLease::default(),
            byte_lease: ShardLease::default(),
        }
    }

    #[inline]
    fn next_rand(&mut self) -> usize {
        let mut x = self.rng_state;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.rng_state = x;
        x as usize
    }

    fn remove_index(&mut self, index: usize) -> (usize, CacheEntry) {
        let (key, entry) = self
            .entries
            .swap_remove_index(index)
            .expect("live cache index");
        let bytes = key.len() + entry.value.len();
        self.payload_bytes -= bytes;
        let cap = self.entries.capacity();
        if cap >= 8192 && self.entries.len() <= cap / 4 {
            let target = self.entries.len().saturating_mul(2).max(16);
            self.entries.shrink_to(target);
        }
        (bytes, entry)
    }

    fn remove_key_hashed(&mut self, hash: u64, key: &[u8]) -> Option<(usize, SmallBytes)> {
        let RawEntryMut::Occupied(occ) = self
            .entries
            .raw_entry_mut_v1()
            .from_hash(hash, |k| k.eq_slice(key))
        else {
            return None;
        };
        let (k, entry) = occ.swap_remove_entry();
        let bytes = k.len() + entry.value.len();
        self.payload_bytes -= bytes;
        let cap = self.entries.capacity();
        if cap >= 8192 && self.entries.len() <= cap / 4 {
            let target = self.entries.len().saturating_mul(2).max(16);
            self.entries.shrink_to(target);
        }
        Some((bytes, entry.value))
    }

    // Sample independent pseudo-random indices across the shard (avoiding contiguous
    // insertion-time correlation) and break coarse-ms timestamp ties in favor of larger
    // entries so byte-deficit evictions reclaim capacity with fewer victims.
    fn evict_one_sampled(
        &mut self,
        now: u64,
        protect: Option<usize>,
    ) -> Option<(usize, bool, SmallBytes)> {
        let available = self.entries.len() - usize::from(protect.is_some());
        if available == 0 {
            return None;
        }
        let samples = SAMPLE_K.min(available);
        let mut best = 0;
        let mut oldest = u64::MAX;
        let mut best_bytes = 0usize;
        let contiguous = available <= SAMPLE_K;
        let start = if contiguous { 0 } else { self.next_rand() % available };
        for step in 0..samples {
            let offset = if contiguous {
                step
            } else if step == 0 {
                start
            } else {
                self.next_rand() % available
            };
            let idx = offset + usize::from(protect.is_some_and(|p| p <= offset));
            let (k, entry) = self.entries.get_index(idx).unwrap();
            if entry.is_expired(now) {
                best = idx;
                break;
            }
            let ts = entry.last_access_ms.load(Ordering::Relaxed);
            let bytes = k.len() + entry.value.len();
            if step == 0 || ts < oldest || (ts == oldest && bytes > best_bytes) {
                best = idx;
                oldest = ts;
                best_bytes = bytes;
            }
        }
        let (bytes, entry) = self.remove_index(best);
        Some((bytes, entry.is_expired(now), entry.value))
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CacheStats {
    pub hits: u64,
    pub misses: u64,
    pub evictions: u64,
    pub expirations: u64,
}

struct ShardSlot {
    lock: RwLock<CacheShard>,
    live: ShardLive,
    hits: AtomicU64,
    misses: AtomicU64,
}

struct PooledCacheShards {
    shards: Box<[CachePadded<ShardSlot>]>,
    hasher: FastBuildHasher,
}

/// W3-05b: Per-bucket O(1) shard pools (`1..=256` shards) eliminating cross-bucket lock contention.
fn cache_shard_pools() -> &'static [Mutex<Vec<PooledCacheShards>>; crate::hw_limits::POOL_BUCKETS] {
    static POOLS: OnceLock<[Mutex<Vec<PooledCacheShards>>; crate::hw_limits::POOL_BUCKETS]> =
        OnceLock::new();
    POOLS.get_or_init(|| std::array::from_fn(|_| Mutex::new(Vec::new())))
}

pub struct CacheTable {
    shards: Box<[CachePadded<ShardSlot>]>,
    shard_mask: usize,
    hasher: FastBuildHasher,
    #[cfg(all(target_os = "linux", target_pointer_width = "64"))]
    epoch_ms: u64,
    #[cfg(not(all(target_os = "linux", target_pointer_width = "64")))]
    epoch: Instant,
    max_entries: usize,
    max_bytes: usize,
    row_quota: ChunkedQuota,
    byte_quota: ChunkedQuota,
    evictions: CachePadded<AtomicU64>,
    expirations: CachePadded<AtomicU64>,
    sweep_cursor: CachePadded<std::sync::atomic::AtomicUsize>,
    reclaiming: CachePadded<std::sync::atomic::AtomicBool>,
}

impl Drop for CacheTable {
    fn drop(&mut self) {
        let count = self.shards.len();
        let Some(bucket_idx) = crate::hw_limits::pool_bucket_index(count) else {
            return;
        };
        let cap = crate::hw_limits::max_aux_pooled_for_bucket(count);
        if cap == 0 {
            return;
        }
        let pool_ref = &cache_shard_pools()[bucket_idx];
        let Ok(pool) = pool_ref.try_lock() else {
            return;
        };
        if pool.len() >= cap {
            return;
        }
        drop(pool);
        for (i, slot) in self.shards.iter_mut().enumerate() {
            let shard = slot.0.lock.get_mut().unwrap_or_else(|e| e.into_inner());
            if shard.entries.capacity() >= 8192 {
                let h = *shard.entries.hasher();
                shard.entries = IndexMap::with_hasher(h);
            } else {
                shard.entries.clear();
            }
            shard.payload_bytes = 0;
            shard.expire_cursor = 0;
            shard.rng_state = 0x9e37_79b9_7f4a_7c15u64.wrapping_mul((i as u64) + 1) | 1;
            shard.row_lease = ShardLease::default();
            shard.byte_lease = ShardLease::default();
            *slot.0.live.rows.get_mut() = 0;
            *slot.0.live.bytes.get_mut() = 0;
            *slot.0.hits.get_mut() = 0;
            *slot.0.misses.get_mut() = 0;
        }
        let empty: Box<[CachePadded<ShardSlot>]> = Box::new([]);
        let shards = std::mem::replace(&mut self.shards, empty);
        if let Ok(mut pool) = pool_ref.try_lock() {
            if pool.len() < cap {
                pool.push(PooledCacheShards {
                    shards,
                    hasher: self.hasher,
                });
            }
        }
    }
}

impl CacheTable {
    pub fn new(shards: usize, max_entries: usize, max_bytes: usize) -> Self {
        let shard_count = shards.max(1).next_power_of_two();
        let max_entries = max_entries.max(1);
        let max_bytes = max_bytes.max(1);
        if let Some(bucket_idx) = crate::hw_limits::pool_bucket_index(shard_count) {
            if let Ok(mut pool) = cache_shard_pools()[bucket_idx].try_lock() {
                if let Some(pooled) = pool.pop() {
                    return Self {
                        shards: pooled.shards,
                        shard_mask: shard_count - 1,
                        hasher: pooled.hasher,
                        #[cfg(all(target_os = "linux", target_pointer_width = "64"))]
                        epoch_ms: monotonic_coarse_ms(),
                        #[cfg(not(all(target_os = "linux", target_pointer_width = "64")))]
                        epoch: Instant::now(),
                        max_entries,
                        max_bytes,
                        row_quota: ChunkedQuota::new(max_entries, shard_count, ROW_LEASE_CHUNK),
                        byte_quota: ChunkedQuota::new(max_bytes, shard_count, BYTE_LEASE_CHUNK),
                        evictions: CachePadded(AtomicU64::new(0)),
                        expirations: CachePadded(AtomicU64::new(0)),
                        sweep_cursor: CachePadded(std::sync::atomic::AtomicUsize::new(0)),
                        reclaiming: CachePadded(std::sync::atomic::AtomicBool::new(false)),
                    };
                }
            }
        }
        let hasher = FastBuildHasher::new();
        let shard_vec: Vec<_> = (0..shard_count)
            .map(|i| {
                let seed = 0x9e37_79b9_7f4a_7c15u64.wrapping_mul((i as u64) + 1);
                CachePadded(ShardSlot {
                    lock: RwLock::new(CacheShard::new(hasher, seed)),
                    live: ShardLive::new(),
                    hits: AtomicU64::new(0),
                    misses: AtomicU64::new(0),
                })
            })
            .collect();
        Self {
            shards: shard_vec.into_boxed_slice(),
            shard_mask: shard_count - 1,
            hasher,
            #[cfg(all(target_os = "linux", target_pointer_width = "64"))]
            epoch_ms: monotonic_coarse_ms(),
            #[cfg(not(all(target_os = "linux", target_pointer_width = "64")))]
            epoch: Instant::now(),
            max_entries,
            max_bytes,
            row_quota: ChunkedQuota::new(max_entries, shard_count, ROW_LEASE_CHUNK),
            byte_quota: ChunkedQuota::new(max_bytes, shard_count, BYTE_LEASE_CHUNK),
            evictions: CachePadded(AtomicU64::new(0)),
            expirations: CachePadded(AtomicU64::new(0)),
            sweep_cursor: CachePadded(std::sync::atomic::AtomicUsize::new(0)),
            reclaiming: CachePadded(std::sync::atomic::AtomicBool::new(false)),
        }
    }

    #[inline(always)]
    fn now_ms(&self) -> u64 {
        #[cfg(all(target_os = "linux", target_pointer_width = "64"))]
        {
            monotonic_coarse_ms()
                .saturating_sub(self.epoch_ms)
                .saturating_add(1)
        }
        #[cfg(not(all(target_os = "linux", target_pointer_width = "64")))]
        {
            (self.epoch.elapsed().as_millis() as u64).saturating_add(1)
        }
    }

    #[inline(always)]
    fn hash_and_shard(&self, key: &[u8]) -> (u64, usize) {
        let hash = self.hasher.hash_bytes(key);
        let idx = self.hasher.shard_from_hash(hash, self.shards.len());
        (hash, idx)
    }

    #[cfg(test)]
    #[inline]
    fn shard_index(&self, key: &[u8]) -> usize {
        self.hash_and_shard(key).1
    }

    fn reclaim_leases(&self) -> bool {
        if self
            .reclaiming
            .0
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
            .is_err()
        {
            // Wait with bounded backoff for the in-progress reclaim to finish
            // flushing leases before the caller retries quota acquisition.
            for spin in 0..256u32 {
                if !self.reclaiming.0.load(Ordering::Acquire) {
                    return true;
                }
                if spin < 32 {
                    std::hint::spin_loop();
                } else {
                    std::thread::yield_now();
                }
            }
            return !self.reclaiming.0.load(Ordering::Acquire);
        }
        struct ResetReclaim<'a>(&'a std::sync::atomic::AtomicBool);
        impl Drop for ResetReclaim<'_> {
            fn drop(&mut self) {
                self.0.store(false, Ordering::Release);
            }
        }
        let _guard = ResetReclaim(&self.reclaiming.0);
        for slot in self.shards.iter() {
            let mut guard = slot.0.lock.write().unwrap_or_else(|e| e.into_inner());
            self.row_quota.flush(&mut guard.row_lease);
            self.byte_quota.flush(&mut guard.byte_lease);
        }
        true
    }

    pub fn len(&self) -> usize {
        // `row_quota` strictly bounds instantaneous live entries to `max_entries`.
        // A lock-free cross-shard sum can transiently observe pre-eviction shard `i`
        // alongside post-insert shard `j > i`; clamping preserves linearizability
        // without adding global atomic contention on writes.
        self.shards
            .iter()
            .map(|s| s.0.live.rows.load(Ordering::Acquire))
            .sum::<usize>()
            .min(self.max_entries)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn limits(&self) -> (usize, usize) {
        (self.max_entries, self.max_bytes)
    }

    pub fn reclamation_size(&mut self) -> (usize, usize) {
        (
            self.shards
                .iter_mut()
                .map(|s| s.0.lock.get_mut().unwrap_or_else(|e| e.into_inner()).entries.capacity())
                .sum(),
            self.used_bytes(),
        )
    }

    pub fn used_bytes(&self) -> usize {
        self.shards
            .iter()
            .map(|s| s.0.live.bytes.load(Ordering::Acquire))
            .sum::<usize>()
            .min(self.max_bytes)
    }

    /// A page examines a bounded number of slots even when every item has expired.
    /// Sampling never touches TTL, LRU, hits or misses.
    pub fn preview(&self,cursor:u64,limit:usize)->Option<(Option<u64>,Vec<crate::snapshots::RowPreview>)>{
        let count=self.shards.len() as u64;
        let mut shard_id=cursor%count;let mut offset=usize::try_from(cursor/count).ok()?;
        let limit=limit.clamp(1,64);let now=self.now_ms();let mut examined=0;let mut rows=Vec::with_capacity(limit);
        let stop=shard_id.saturating_add((2*limit) as u64);
        while shard_id<count{
            if shard_id==stop{return Some((Some(shard_id),rows));}
            let shard=self.shards[shard_id as usize].0.lock.try_read().ok()?;
            while let Some((key,row))=shard.entries.get_index(offset){
                if rows.len()==limit||examined==limit*2{
                    return Some((Some((offset as u64).checked_mul(count)?.checked_add(shard_id)?),rows));
                }
                if !row.is_expired(now){rows.push(crate::snapshots::RowPreview::from_slices(key,&row.value));}
                offset+=1;examined+=1;
            }
            offset=0;shard_id+=1;
        }
        Some((None,rows))
    }

    pub fn stats(&self) -> CacheStats {
        let mut hits = 0u64;
        let mut misses = 0u64;
        for shard in self.shards.iter() {
            hits += shard.0.hits.load(Ordering::Relaxed);
            misses += shard.0.misses.load(Ordering::Relaxed);
        }
        CacheStats {
            hits,
            misses,
            evictions: self.evictions.0.load(Ordering::Relaxed),
            expirations: self.expirations.0.load(Ordering::Relaxed),
        }
    }

    /// Read-lock-only hot path. Uses monotonic `fetch_max` so concurrent readers
    /// never regress `last_access_ms` or require write-lock upgrades.
    pub fn get(&self, key: &[u8]) -> Option<Arc<[u8]>> {
        self.get_small(key).map(|v| v.to_arc())
    }

    pub fn get_small(&self, key: &[u8]) -> Option<SmallBytes> {
        let (hash, idx) = self.hash_and_shard(key);
        let slot = &self.shards[idx].0;
        let now = self.now_ms();
        let expired = {
            let guard = slot.lock.read().unwrap_or_else(|e| e.into_inner());
            match guard.entries.raw_entry_v1().from_hash(hash, |k| k.eq_slice(key)) {
                None => {
                    slot.misses.fetch_add(1, Ordering::Relaxed);
                    return None;
                }
                Some((_, entry)) => {
                    if !entry.is_expired(now) {
                        if entry.last_access_ms.load(Ordering::Relaxed) < now {
                            entry.last_access_ms.fetch_max(now, Ordering::Relaxed);
                        }
                        slot.hits.fetch_add(1, Ordering::Relaxed);
                        return Some(entry.value.clone());
                    }
                    true
                }
            }
        };
        if expired {
            self.expire_key_if_still_expired(idx, hash, key);
        }
        slot.misses.fetch_add(1, Ordering::Relaxed);
        None
    }

    /// Zero-clone 8-byte u64 fast path for JIT fused `cache_table:get` + `unpack_u64`.
    pub fn get_u64(&self, key: &[u8], little: bool) -> Option<(usize, u64)> {
        let (hash, idx) = self.hash_and_shard(key);
        let slot = &self.shards[idx].0;
        let now = self.now_ms();
        let expired = {
            let guard = slot.lock.read().unwrap_or_else(|e| e.into_inner());
            match guard.entries.raw_entry_v1().from_hash(hash, |k| k.eq_slice(key)) {
                None => {
                    slot.misses.fetch_add(1, Ordering::Relaxed);
                    return None;
                }
                Some((_, entry)) => {
                    if !entry.is_expired(now) {
                        if entry.last_access_ms.load(Ordering::Relaxed) < now {
                            entry.last_access_ms.fetch_max(now, Ordering::Relaxed);
                        }
                        slot.hits.fetch_add(1, Ordering::Relaxed);
                        let bytes = entry.value.as_slice();
                        let val = if let Ok(arr) = <[u8; 8]>::try_from(bytes) {
                            if little {
                                u64::from_le_bytes(arr)
                            } else {
                                u64::from_be_bytes(arr)
                            }
                        } else {
                            0
                        };
                        return Some((bytes.len(), val));
                    }
                    true
                }
            }
        };
        if expired {
            self.expire_key_if_still_expired(idx, hash, key);
        }
        slot.misses.fetch_add(1, Ordering::Relaxed);
        None
    }

    #[cold]
    fn expire_key_if_still_expired(&self, idx: usize, hash: u64, key: &[u8]) {
        let slot = &self.shards[idx].0;
        let dropped = {
            let mut guard = slot.lock.write().unwrap_or_else(|e| e.into_inner());
            let now = self.now_ms();
            let still_expired = guard
                .entries
                .raw_entry_v1()
                .from_hash(hash, |k| k.eq_slice(key))
                .is_some_and(|(_, e)| e.is_expired(now));
            if still_expired {
                if let Some((freed, val)) = guard.remove_key_hashed(hash, key) {
                    slot.live.rows.store(guard.entries.len(), Ordering::Release);
                    slot.live.bytes.store(guard.payload_bytes, Ordering::Release);
                    self.byte_quota.release(&mut guard.byte_lease, freed);
                    self.row_quota.release(&mut guard.row_lease, 1);
                    self.expirations.0.fetch_add(1, Ordering::Relaxed);
                    Some(val)
                } else {
                    None
                }
            } else {
                None
            }
        };
        drop(dropped);
    }

    /// Insert or update an entry with optional millisecond TTL (`0` = no expiration).
    /// Strictly enforces `max_entries` and `max_bytes` via chunked atomic quota reservation
    /// and O(1) sampled LRU eviction across shards, dropping evicted values off-lock.
    pub fn put_ex(&self, key: &[u8], value: &[u8], ttl_ms: u64) -> Result<bool, Error> {
        let entry_bytes = key.len().saturating_add(value.len());
        if entry_bytes > self.max_bytes {
            return Err(Error::ByteLimit);
        }
        let (hash, idx) = self.hash_and_shard(key);
        let slot = &self.shards[idx].0;
        let mut remaining = (entry_bytes / 16).max(4096).min(self.max_entries.max(4096));
        let mut dropped = Vec::new();
        let mut reclaimed = false;
        for attempt in 0..5 {
            let greedy = attempt == 0 && !reclaimed;
            let mut guard = slot.lock.write().unwrap_or_else(|e| e.into_inner());
            let now = self.now_ms();
            let expires = if ttl_ms == 0 {
                0
            } else {
                now.saturating_add(ttl_ms)
            };
            let mut need_reclaim = false;
            let (fresh, needed) = loop {
                let CacheShard {
                    entries,
                    payload_bytes,
                    row_lease,
                    byte_lease,
                    ..
                } = &mut *guard;
                let (position, fresh, needed) = match entries
                    .raw_entry_mut_v1()
                    .from_hash(hash, |k| k.eq_slice(key))
                {
                    RawEntryMut::Occupied(mut occ) => {
                        let pos = occ.index();
                        let entry = occ.get_mut();
                        let old_len = entry.value.len();
                        let new_len = value.len();
                        let extra = new_len.saturating_sub(old_len);
                        if self.byte_quota.try_take(byte_lease, extra, greedy).is_ok() {
                            let old = if old_len == new_len
                                && entry.value.try_overwrite_in_place(value)
                            {
                                None
                            } else {
                                Some(std::mem::replace(
                                    &mut entry.value,
                                    SmallBytes::from_slice(value),
                                ))
                            };
                            entry.expires_at_ms = expires;
                            entry.last_access_ms.store(now, Ordering::Relaxed);
                            let freed = old_len.saturating_sub(new_len);
                            *payload_bytes = *payload_bytes - old_len + new_len;
                            slot.live.bytes.store(*payload_bytes, Ordering::Release);
                            if freed > 0 {
                                self.byte_quota.release(byte_lease, freed);
                            }
                            drop(guard);
                            drop(old);
                            return Ok(true);
                        }
                        (Some(pos), false, extra)
                    }
                    RawEntryMut::Vacant(vac) => {
                        let admitted = if self.row_quota.try_take(row_lease, 1, greedy).is_ok() {
                            if self.byte_quota.try_take(byte_lease, entry_bytes, greedy).is_ok() {
                                true
                            } else {
                                self.row_quota.release(row_lease, 1);
                                false
                            }
                        } else {
                            false
                        };
                        if admitted {
                            vac.insert_hashed_nocheck(
                                hash,
                                SmallBytes::from_slice(key),
                                CacheEntry {
                                    value: SmallBytes::from_slice(value),
                                    expires_at_ms: expires,
                                    last_access_ms: AtomicU64::new(now),
                                },
                            );
                            *payload_bytes += entry_bytes;
                            slot.live.rows.store(entries.len(), Ordering::Release);
                            slot.live.bytes.store(*payload_bytes, Ordering::Release);
                            return Ok(true);
                        }
                        (None, true, entry_bytes)
                    }
                };
                if !reclaimed {
                    let global_bytes = self.used_bytes();
                    let global_rows = if fresh { self.len() } else { 0 };
                    let truly_full = (fresh && global_rows >= self.max_entries)
                        || global_bytes.saturating_add(needed) > self.max_bytes;
                    if !truly_full {
                        need_reclaim = true;
                        break (fresh, needed);
                    }
                    reclaimed = true;
                }
                if remaining == 0 {
                    return Err(Error::ByteLimit);
                }
                if let Some((freed, expired, val)) = guard.evict_one_sampled(now, position) {
                    slot.live.rows.store(guard.entries.len(), Ordering::Release);
                    slot.live.bytes.store(guard.payload_bytes, Ordering::Release);
                    self.byte_quota.release(&mut guard.byte_lease, freed);
                    self.row_quota.release(&mut guard.row_lease, 1);
                    self.record_victim(expired);
                    dropped.push(val);
                    remaining -= 1;
                } else {
                    break (fresh, needed);
                }
            };
            drop(guard);
            dropped.clear();
            if need_reclaim {
                if self.reclaim_leases() {
                    reclaimed = true;
                }
                continue;
            }
            // Release the target lock before taking another shard. The target
            // key and both quotas are checked again on the next attempt.
            let byte_target = self.max_bytes - needed;
            let mut est_rows = self.len();
            let mut est_bytes = self.used_bytes();
            let still_full = |r: usize, b: usize| {
                (fresh && r >= self.max_entries) || b > byte_target
            };
            let start_off = self.sweep_cursor.0.fetch_add(1, Ordering::Relaxed);
            for blocking_pass in [false, true] {
                if !still_full(est_rows, est_bytes) || remaining == 0 {
                    break;
                }
                for step in 1..self.shards.len() {
                    if !still_full(est_rows, est_bytes) || remaining == 0 {
                        break;
                    }
                    let peer_idx = (idx + ((start_off + step) & self.shard_mask)) & self.shard_mask;
                    if peer_idx == idx {
                        continue;
                    }
                    let other_slot = &self.shards[peer_idx].0;
                    if other_slot.live.rows.load(Ordering::Relaxed) == 0 {
                        continue;
                    }
                    let mut other = if blocking_pass {
                        other_slot.lock.write().unwrap_or_else(|e| e.into_inner())
                    } else {
                        match other_slot.lock.try_write() {
                            Ok(g) => g,
                            Err(_) => continue,
                        }
                    };
                    let per_shard_byte_goal = needed.div_ceil(4).max(1024);
                    let mut shard_freed = 0usize;
                    while remaining > 0
                        && still_full(est_rows, est_bytes)
                        && (blocking_pass || shard_freed < per_shard_byte_goal)
                    {
                        let Some((freed, expired, val)) = other.evict_one_sampled(now, None) else {
                            break;
                        };
                        other_slot.live.rows.store(other.entries.len(), Ordering::Release);
                        other_slot.live.bytes.store(other.payload_bytes, Ordering::Release);
                        self.byte_quota.release(&mut other.byte_lease, freed);
                        self.row_quota.release(&mut other.row_lease, 1);
                        self.record_victim(expired);
                        dropped.push(val);
                        remaining -= 1;
                        shard_freed += freed;
                        est_rows = est_rows.saturating_sub(1);
                        est_bytes = est_bytes.saturating_sub(freed);
                    }
                    self.row_quota.flush(&mut other.row_lease);
                    self.byte_quota.flush(&mut other.byte_lease);
                    drop(other);
                    dropped.clear();
                }
            }
        }
        if self.len() >= self.max_entries {
            Err(Error::Full)
        } else {
            Err(Error::ByteLimit)
        }
    }

    #[inline]
    fn record_victim(&self, expired: bool) {
        let counter = if expired {
            &self.expirations
        } else {
            &self.evictions
        };
        counter.0.fetch_add(1, Ordering::Relaxed);
    }

    pub fn put(&self, key: &[u8], value: &[u8]) -> Result<bool, Error> {
        self.put_ex(key, value, 0)
    }

    /// Remaining TTL in milliseconds (`Some(0)` if persistent, `None` if missing or expired).
    pub fn ttl(&self, key: &[u8]) -> Option<u64> {
        let (hash, idx) = self.hash_and_shard(key);
        let guard = self.shards[idx].0.lock.read().unwrap_or_else(|e| e.into_inner());
        let (_, entry) = guard
            .entries
            .raw_entry_v1()
            .from_hash(hash, |k| k.eq_slice(key))?;
        if entry.expires_at_ms == 0 {
            return Some(0);
        }
        let now = self.now_ms();
        if now >= entry.expires_at_ms {
            None
        } else {
            Some(entry.expires_at_ms.saturating_sub(now).max(1))
        }
    }

    /// Remove expiration from a live key. Returns `true` if the key existed and was live.
    pub fn persist(&self, key: &[u8]) -> bool {
        let (hash, idx) = self.hash_and_shard(key);
        let slot = &self.shards[idx].0;
        let dropped = {
            let mut guard = slot.lock.write().unwrap_or_else(|e| e.into_inner());
            let now = self.now_ms();
            let RawEntryMut::Occupied(mut occ) = guard
                .entries
                .raw_entry_mut_v1()
                .from_hash(hash, |k| k.eq_slice(key))
            else {
                return false;
            };
            if occ.get().is_expired(now) {
                let (k, entry) = occ.swap_remove_entry();
                let freed = k.len() + entry.value.len();
                guard.payload_bytes -= freed;
                slot.live.rows.store(guard.entries.len(), Ordering::Release);
                slot.live.bytes.store(guard.payload_bytes, Ordering::Release);
                self.byte_quota.release(&mut guard.byte_lease, freed);
                self.row_quota.release(&mut guard.row_lease, 1);
                self.expirations.0.fetch_add(1, Ordering::Relaxed);
                Some((k, entry.value))
            } else {
                occ.get_mut().expires_at_ms = 0;
                return true;
            }
        };
        drop(dropped);
        false
    }

    /// Refresh LRU timestamp for a live key without reading its payload.
    pub fn touch(&self, key: &[u8]) -> bool {
        let (hash, idx) = self.hash_and_shard(key);
        let now = self.now_ms();
        let guard = self.shards[idx].0.lock.read().unwrap_or_else(|e| e.into_inner());
        let Some((_, entry)) = guard
            .entries
            .raw_entry_v1()
            .from_hash(hash, |k| k.eq_slice(key))
        else {
            return false;
        };
        if entry.is_expired(now) {
            return false;
        }
        if entry.last_access_ms.load(Ordering::Relaxed) < now {
            entry.last_access_ms.fetch_max(now, Ordering::Relaxed);
        }
        true
    }

    pub fn remove(&self, key: &[u8]) -> bool {
        let (hash, idx) = self.hash_and_shard(key);
        let slot = &self.shards[idx].0;
        let now = self.now_ms();
        let (was_live, dropped) = {
            let mut guard = slot.lock.write().unwrap_or_else(|e| e.into_inner());
            let RawEntryMut::Occupied(occ) = guard
                .entries
                .raw_entry_mut_v1()
                .from_hash(hash, |k| k.eq_slice(key))
            else {
                return false;
            };
            let expired = occ.get().is_expired(now);
            let (k, entry) = occ.swap_remove_entry();
            let freed = k.len() + entry.value.len();
            guard.payload_bytes -= freed;
            slot.live.rows.store(guard.entries.len(), Ordering::Release);
            slot.live.bytes.store(guard.payload_bytes, Ordering::Release);
            self.byte_quota.release(&mut guard.byte_lease, freed);
            self.row_quota.release(&mut guard.row_lease, 1);
            if expired {
                self.expirations.0.fetch_add(1, Ordering::Relaxed);
            }
            (!expired, (k, entry.value))
        };
        drop(dropped);
        was_live
    }

    /// Actively sweep expired entries with BOTH an eviction budget AND a strict
    /// scan budget (`max_scans`) using a rotating shard cursor (P1-14).
    pub fn evict_expired(&self, budget: usize) -> usize {
        if budget == 0 {
            return 0;
        }
        let now = self.now_ms();
        let max_scans = budget.saturating_mul(4).max(64);
        let mut scanned = 0usize;
        let mut removed = 0usize;
        let total_shards = self.shards.len();
        let start_shard = self.sweep_cursor.0.fetch_add(1, Ordering::Relaxed) & self.shard_mask;

        for offset in 0..total_shards {
            if removed >= budget || scanned >= max_scans {
                break;
            }
            let s = (start_shard + offset) & self.shard_mask;
            let slot = &self.shards[s].0;
            let mut dropped_off_lock = Vec::new();
            {
                let mut guard = slot.lock.write().unwrap_or_else(|e| e.into_inner());
                let initial_len = guard.entries.len();
                if initial_len == 0 {
                    guard.expire_cursor = 0;
                } else {
                    let mut cursor = guard.expire_cursor % initial_len;
                    let mut shard_steps = 0usize;
                    let mut shard_removed = 0usize;
                    let mut shard_freed = 0usize;
                    while scanned < max_scans
                        && removed < budget
                        && shard_steps < initial_len
                        && !guard.entries.is_empty()
                    {
                        if cursor >= guard.entries.len() {
                            cursor = 0;
                        }
                        scanned += 1;
                        shard_steps += 1;
                        let expired = guard.entries.get_index(cursor).unwrap().1.is_expired(now);
                        if expired {
                            let (freed, entry) = guard.remove_index(cursor);
                            shard_freed += freed;
                            shard_removed += 1;
                            dropped_off_lock.push(entry.value);
                            removed += 1;
                            // Do NOT advance cursor: swap_remove moved the tail element into `cursor`.
                        } else {
                            cursor += 1;
                        }
                    }
                    if shard_removed > 0 {
                        slot.live.rows.store(guard.entries.len(), Ordering::Release);
                        slot.live.bytes.store(guard.payload_bytes, Ordering::Release);
                        self.byte_quota.release(&mut guard.byte_lease, shard_freed);
                        self.row_quota.release(&mut guard.row_lease, shard_removed);
                        self.expirations
                            .0
                            .fetch_add(shard_removed as u64, Ordering::Relaxed);
                    }
                    guard.expire_cursor = if guard.entries.is_empty() {
                        0
                    } else {
                        cursor % guard.entries.len()
                    };
                }
            }
            drop(dropped_off_lock);
        }
        removed
    }

    /// Per-shard clear that subtracts ONLY what each shard actually removed and
    /// drops drained memory outside the shard lock (P0-04 & P1-15).
    pub fn clear(&self) -> usize {
        let (total, detached) = self.clear_detached();
        drop(detached);
        total
    }

    /// Detach all shard maps + key rings so large clears can be dropped off Actor worker threads (`AUD-05`).
    pub fn clear_detached(&self) -> (usize, Vec<Box<dyn std::any::Any + Send>>) {
        let mut total = 0usize;
        let mut detached: Vec<Box<dyn std::any::Any + Send>> = Vec::new();
        for shard in self.shards.iter() {
            let slot = &shard.0;
            let drained = {
                let mut guard = slot.lock.write().unwrap_or_else(|e| e.into_inner());
                if guard.entries.capacity() == 0 {
                    self.row_quota.flush(&mut guard.row_lease);
                    self.byte_quota.flush(&mut guard.byte_lease);
                    continue;
                }
                let hasher = *guard.entries.hasher();
                let drained = std::mem::replace(&mut guard.entries, IndexMap::with_hasher(hasher));
                let freed_bytes = std::mem::take(&mut guard.payload_bytes);
                let freed_rows = drained.len();
                guard.expire_cursor = 0;
                slot.live.rows.store(0, Ordering::Release);
                slot.live.bytes.store(0, Ordering::Release);
                self.byte_quota.release(&mut guard.byte_lease, freed_bytes);
                self.row_quota.release(&mut guard.row_lease, freed_rows);
                self.row_quota.flush(&mut guard.row_lease);
                self.byte_quota.flush(&mut guard.byte_lease);
                drained
            };
            total += drained.len();
            detached.push(Box::new(drained));
        }
        (total, detached)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;
    use std::time::Duration;

    #[test]
    fn growing_value_keeps_original_and_bounds_cross_shard_eviction() {
        let cache = CacheTable::new(2, 401, 401 * 9);
        let key = 0u64.to_be_bytes();
        cache.put(&key, b"x").unwrap();
        let target = cache.shard_index(&key);
        let victims = (1u64..)
            .map(u64::to_be_bytes)
            .filter(|k| cache.shard_index(k) != target)
            .take(400);
        for victim in victims {
            cache.put(&victim, b"y").unwrap();
        }
        // W3-05f: 400 small entries now evict cleanly without false ByteLimit at 256.
        assert_eq!(cache.put(&key, &vec![7; 3600]), Ok(true));
        assert_eq!(cache.get(&key).unwrap().as_ref(), vec![7; 3600].as_slice());
        assert_eq!(cache.stats().evictions, 400);
        assert_eq!(cache.used_bytes(), 3608);
    }

    #[test]
    fn cache_ttl_expiration_and_persist() {
        let c = CacheTable::new(4, 16, 4096);
        assert!(c.put_ex(b"short", b"v1", 25).unwrap());
        assert!(c.put_ex(b"keep", b"v2", 50).unwrap());
        assert_eq!(c.get(b"short").as_deref(), Some(&b"v1"[..]));
        assert!(c.ttl(b"short").is_some_and(|ms| ms > 0));
        assert!(c.persist(b"keep"));
        assert_eq!(c.ttl(b"keep"), Some(0));

        thread::sleep(Duration::from_millis(40));
        assert_eq!(c.get(b"short"), None);
        assert_eq!(c.get(b"keep").as_deref(), Some(&b"v2"[..]));
        assert!(c.stats().expirations >= 1);
    }

    #[test]
    fn cache_sampled_lru_eviction_respects_bounds() {
        let c = CacheTable::new(4, 4, 4096);
        for i in 0..4u8 {
            c.put(&[b'k', i], b"val").unwrap();
        }
        assert_eq!(c.len(), 4);
        thread::sleep(Duration::from_millis(5));
        assert!(c.touch(b"k\x03"));
        for i in 4..10u8 {
            c.put(&[b'k', i], b"val").unwrap();
            assert!(c.len() <= 4);
        }
        assert!(c.stats().evictions >= 6);
        let cleared = c.clear();
        assert_eq!(cleared, 4);
        assert_eq!(c.len(), 0);
        assert_eq!(c.used_bytes(), 0);
    }

    #[test]
    fn concurrent_writers_eviction_and_clear_never_exceed_bounds_or_underflow() {
        let max_entries = 64usize;
        let max_bytes = 2048usize;
        let c = Arc::new(CacheTable::new(8, max_entries, max_bytes));
        let mut threads = Vec::new();
        for tid in 0..4usize {
            let tbl = Arc::clone(&c);
            threads.push(thread::spawn(move || {
                for i in 0..1000usize {
                    let key = format!("k:{}:{}", tid, i % 128);
                    let val = format!("v:{tid}:{i:04}");
                    let _ = tbl.put_ex(key.as_bytes(), val.as_bytes(), 500);
                    assert!(tbl.len() <= max_entries, "len exceeded: {}", tbl.len());
                    assert!(
                        tbl.used_bytes() <= max_bytes,
                        "used_bytes exceeded: {}",
                        tbl.used_bytes()
                    );
                    if i % 250 == 0 {
                        let _ = tbl.clear();
                    }
                    let _ = tbl.get(key.as_bytes());
                }
            }));
        }
        for t in threads {
            t.join().unwrap();
        }
        assert!(c.len() <= max_entries);
        assert!(c.used_bytes() <= max_bytes);
        let _ = c.clear();
        assert_eq!(c.len(), 0);
        assert_eq!(c.used_bytes(), 0);
    }

    #[test]
    fn aud08_expire_cursor_sweeps_tail_entries_without_starvation() {
        let c = CacheTable::new(4, 4096, 1024 * 1024);
        // Fill with 1000 permanent entries first, then 40 short-TTL entries at the tail.
        for i in 0..1000u32 {
            let k = format!("perm:{i:04}");
            c.put_ex(k.as_bytes(), b"keep", 0).unwrap();
        }
        for i in 0..40u32 {
            let k = format!("ttl:{i:04}");
            c.put_ex(k.as_bytes(), b"temp", 15).unwrap();
        }
        std::thread::sleep(std::time::Duration::from_millis(35));
        let mut total_swept = 0usize;
        for _ in 0..64 {
            total_swept += c.evict_expired(16);
            if total_swept >= 40 {
                break;
            }
        }
        assert_eq!(
            total_swept, 40,
            "expire_cursor must reach all tail expired entries"
        );
        assert_eq!(c.len(), 1000);
    }

    #[test]
    fn cache_table_evicts_by_bytes_for_large_value_without_false_byte_limit() {
        // Fill with 6,000 tiny 16-byte entries (~96 KB total), then insert a 90 KB value
        // into a 128 KB byte-limited cache. Dynamic eviction budget must evict enough
        // tiny entries rather than failing prematurely with ByteLimit after 4096 evictions.
        let c = CacheTable::new(1, 16_384, 128 * 1024);
        for i in 0..6_000u32 {
            let k = format!("k{i:05}");
            let _ = c.put_ex(k.as_bytes(), b"12345678", 0);
        }
        let big = vec![0xABu8; 90 * 1024];
        c.put_ex(b"big-value", &big, 0)
            .expect("large value should evict small entries instead of hitting false ByteLimit");
        assert_eq!(c.get(b"big-value").unwrap().as_ref(), big.as_slice());
        assert!(c.used_bytes() <= 128 * 1024);
    }
}
