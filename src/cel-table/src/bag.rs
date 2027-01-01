//! Sharded multi-value tables (ETS `bag` and `duplicate_bag`-inspired).
//!
//! - `bag` (`allow_duplicates = false`): one key maps to a set of distinct byte
//!   values; inserting an identical `(key, value)` pair is a no-op returning `false`.
//! - `duplicate_bag` (`allow_duplicates = true`): one key maps to a multiset of
//!   byte values; identical `(key, value)` pairs are preserved.
//!
//! Both modes share lock-free atomic entry/byte quotas across shards and always
//! drop evicted/removed storage outside shard locks.

use crate::fast_hash::FastBuildHasher;
use crate::small_bytes::SmallBytes;
use crate::snapshots::Error;
use crate::{
    AlignedShard, ChunkedQuota, ShardLease, ShardLive, BYTE_LEASE_CHUNK, ROW_LEASE_CHUNK,
};
use hashbrown::hash_table::Entry as HashTableEntry;
use hashbrown::HashTable;
use indexmap::IndexSet;
use std::borrow::Cow;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};

const DEDUP_PROMOTE_THRESHOLD: usize = 16;
/// Approximate per-entry Arc/Vec pointer metadata overhead for accurate reclamation sizing (P1-04).
const PER_OBJECT_RECLAIM_BYTES: usize = 32;
const MAX_FALLBACK_NONPOW2_SHARDS: usize = 32;
const MAX_FALLBACK_POOL_ENTRIES: usize = 4;

/// Split memory usage breakdown for accurate attribution (`AUD-03`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TableMemoryUsage {
    pub payload_bytes: usize,
    pub allocated_bytes_estimate: usize,
    pub live_objects: usize,
    pub reserved_bytes: usize,
}

/// Dual item-count + byte budget enforced BEFORE allocating output storage (`AUD-03`).
pub type BagLookupPage = (u64, Vec<Arc<[u8]>>);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LookupBudget {
    pub max_items: usize,
    pub max_bytes: usize,
}

const DEFAULT_LOOKUP_MAX_ITEMS: usize = 65_536;

// Single-value keys stay inline without heap allocation; small multi-value
// buckets and duplicate bags keep a flat vector; large unique bags promote to
// one dense index for membership, pagination, and constant-time removal.
/// W3-05e: Ordered duplicate-bag storage with value -> position index so `lookup_page`
/// keeps exact offset pagination while `contains` / `remove_matching` stay O(1) / O(k).
enum DupPositions {
    Inline { len: u8, slots: [u32; 5] },
    Many(Box<IndexSet<u32, FastBuildHasher>>),
}

impl DupPositions {
    #[inline(always)]
    fn one(idx: u32) -> Self {
        Self::Inline {
            len: 1,
            slots: [idx, 0, 0, 0, 0],
        }
    }

    #[inline]
    fn insert(&mut self, idx: u32, hasher: FastBuildHasher) {
        match self {
            Self::Inline { len, slots } => {
                let n = *len as usize;
                for &existing in &slots[..n] {
                    if existing == idx {
                        return;
                    }
                }
                if n < 5 {
                    slots[n] = idx;
                    *len = (n + 1) as u8;
                } else {
                    let mut set = IndexSet::with_capacity_and_hasher(8, hasher);
                    for &existing in slots.iter() {
                        set.insert(existing);
                    }
                    set.insert(idx);
                    *self = Self::Many(Box::new(set));
                }
            }
            Self::Many(set) => {
                set.insert(idx);
            }
        }
    }

    #[inline]
    fn replace_pos(&mut self, old_idx: u32, new_idx: u32) {
        match self {
            Self::Inline { len, slots } => {
                for slot in &mut slots[..(*len as usize)] {
                    if *slot == old_idx {
                        *slot = new_idx;
                        return;
                    }
                }
            }
            Self::Many(set) => {
                if set.swap_remove(&old_idx) {
                    set.insert(new_idx);
                }
            }
        }
    }
}

struct DupIndexedBag {
    items: Vec<SmallBytes>,
    positions: hashbrown::HashMap<SmallBytes, DupPositions, FastBuildHasher>,
    hasher: FastBuildHasher,
}

impl DupIndexedBag {
    fn from_list(items: Vec<SmallBytes>, hasher: FastBuildHasher) -> Self {
        let mut positions: hashbrown::HashMap<SmallBytes, DupPositions, FastBuildHasher> =
            hashbrown::HashMap::with_capacity_and_hasher(items.len(), hasher);
        for (idx, item) in items.iter().enumerate() {
            let pos = idx as u32;
            match positions.entry_ref(item.as_slice()) {
                hashbrown::hash_map::EntryRef::Occupied(mut occ) => {
                    occ.get_mut().insert(pos, hasher);
                }
                hashbrown::hash_map::EntryRef::Vacant(vac) => {
                    vac.insert(DupPositions::one(pos));
                }
            }
        }
        Self { items, positions, hasher }
    }

    #[inline]
    fn push(&mut self, value: SmallBytes) {
        let idx = self.items.len() as u32;
        let hasher = self.hasher;
        match self.positions.entry_ref(value.as_slice()) {
            hashbrown::hash_map::EntryRef::Occupied(mut occ) => {
                occ.get_mut().insert(idx, hasher);
            }
            hashbrown::hash_map::EntryRef::Vacant(vac) => {
                vac.insert(DupPositions::one(idx));
            }
        }
        self.items.push(value);
    }

    #[inline]
    fn contains(&self, value: &[u8]) -> bool {
        self.positions.contains_key(value)
    }

    #[inline]
    fn swap_remove_at(&mut self, idx: u32, evicted: &mut Vec<SmallBytes>) {
        let last_idx = (self.items.len() - 1) as u32;
        let removed = self.items.swap_remove(idx as usize);
        evicted.push(removed);
        if idx < last_idx {
            let moved_val = &self.items[idx as usize];
            if let Some(moved_positions) = self.positions.get_mut(moved_val.as_slice()) {
                moved_positions.replace_pos(last_idx, idx);
            }
        }
    }

    fn remove_matching(&mut self, value: &[u8], evicted: &mut Vec<SmallBytes>) {
        let Some(pos_entry) = self.positions.remove(value) else {
            return;
        };
        match pos_entry {
            DupPositions::Inline { len, mut slots } => {
                let n = len as usize;
                if n == 1 {
                    self.swap_remove_at(slots[0], evicted);
                } else if n == 2 {
                    let (hi, lo) = if slots[0] >= slots[1] {
                        (slots[0], slots[1])
                    } else {
                        (slots[1], slots[0])
                    };
                    self.swap_remove_at(hi, evicted);
                    self.swap_remove_at(lo, evicted);
                } else {
                    let active = &mut slots[..n];
                    active.sort_unstable_by(|a, b| b.cmp(a));
                    for &idx in active.iter() {
                        self.swap_remove_at(idx, evicted);
                    }
                }
            }
            DupPositions::Many(pos_set) => {
                let mut pos_list: Vec<u32> = pos_set.into_iter().collect();
                pos_list.sort_unstable_by(|a, b| b.cmp(a));
                for idx in pos_list {
                    self.swap_remove_at(idx, evicted);
                }
            }
        }
        if self.items.capacity() >= 8192 && self.items.len() <= self.items.capacity() / 4 {
            self.items.shrink_to_fit();
        }
        if self.positions.capacity() >= 8192 && self.positions.len() <= self.positions.capacity() / 4 {
            self.positions.shrink_to_fit();
        }
    }
}

enum BagItems {
    One(SmallBytes),
    List(Vec<SmallBytes>),
    Indexed(Box<IndexSet<SmallBytes, FastBuildHasher>>),
    DupIndexed(Box<DupIndexedBag>),
}

impl BagItems {
    #[inline]
    fn len(&self) -> usize {
        match self {
            Self::One(_) => 1,
            Self::List(v) => v.len(),
            Self::Indexed(set) => set.len(),
            Self::DupIndexed(dup) => dup.items.len(),
        }
    }

    #[inline]
    fn at(&self, index: usize) -> &SmallBytes {
        match self {
            Self::One(v) => {
                debug_assert_eq!(index, 0);
                v
            }
            Self::List(v) => &v[index],
            Self::Indexed(set) => &set[index],
            Self::DupIndexed(dup) => &dup.items[index],
        }
    }
}

struct BagBucket {
    items: BagItems,
    value_bytes: usize,
    page_base: AtomicU64,
}

impl BagBucket {
    #[inline]
    fn with_first(value: SmallBytes) -> Self {
        Self {
            value_bytes: value.len(),
            items: BagItems::One(value),
            page_base: AtomicU64::new(0),
        }
    }

    #[inline]
    fn contains(&self, value: &[u8]) -> bool {
        match &self.items {
            BagItems::One(v) => v.eq_slice(value),
            BagItems::List(items) => items.iter().any(|v| v.eq_slice(value)),
            BagItems::Indexed(set) => set.contains(value),
            BagItems::DupIndexed(dup) => dup.contains(value),
        }
    }

    fn push(
        &mut self,
        value: SmallBytes,
        allow_duplicates: bool,
        hasher: FastBuildHasher,
    ) {
        self.value_bytes += value.len();
        *self.page_base.get_mut() = 0;
        match &mut self.items {
            BagItems::One(_) => {
                let BagItems::One(first) =
                    std::mem::replace(&mut self.items, BagItems::List(Vec::with_capacity(4)))
                else {
                    unreachable!();
                };
                let BagItems::List(items) = &mut self.items else {
                    unreachable!();
                };
                items.push(first);
                items.push(value);
            }
            BagItems::List(items)
                if !allow_duplicates && items.len() >= DEDUP_PROMOTE_THRESHOLD =>
            {
                let mut set = IndexSet::with_capacity_and_hasher(items.len() + 1, hasher);
                set.extend(items.drain(..));
                set.insert(value);
                self.items = BagItems::Indexed(Box::new(set));
            }
            BagItems::List(items)
                if allow_duplicates && items.len() >= DEDUP_PROMOTE_THRESHOLD =>
            {
                let mut taken = std::mem::take(items);
                taken.push(value);
                self.items = BagItems::DupIndexed(Box::new(DupIndexedBag::from_list(taken, hasher)));
            }
            BagItems::List(items) => items.push(value),
            BagItems::Indexed(set) => {
                set.insert(value);
            }
            BagItems::DupIndexed(dup) => {
                dup.push(value);
            }
        }
    }

    fn remove_matching(
        &mut self,
        value: &[u8],
        evicted: &mut Vec<SmallBytes>,
    ) {
        let start = evicted.len();
        match &mut self.items {
            BagItems::One(v) => {
                if v.eq_slice(value) {
                    let BagItems::One(removed) =
                        std::mem::replace(&mut self.items, BagItems::List(Vec::new()))
                    else {
                        unreachable!();
                    };
                    evicted.push(removed);
                }
            }
            BagItems::Indexed(set) => {
                let Some(removed) = set.swap_take(value) else {
                    return;
                };
                evicted.push(removed);
                if set.len() < DEDUP_PROMOTE_THRESHOLD / 2 {
                    self.items = BagItems::List(set.drain(..).collect());
                } else if set.capacity() >= 8192 && set.len() <= set.capacity() / 8 {
                    set.shrink_to_fit();
                }
            }
            BagItems::List(items) => {
                let mut i = 0;
                while i < items.len() {
                    if items[i].eq_slice(value) {
                        evicted.push(items.swap_remove(i));
                    } else {
                        i += 1;
                    }
                }
                if items.capacity() >= 8192 && items.len() <= items.capacity() / 4 {
                    items.shrink_to_fit();
                }
            }
            BagItems::DupIndexed(dup) => {
                dup.remove_matching(value, evicted);
                if dup.items.len() < DEDUP_PROMOTE_THRESHOLD / 2 {
                    self.items = BagItems::List(std::mem::take(&mut dup.items));
                }
            }
        }
        let removed = evicted.len() - start;
        if removed != 0 {
            self.value_bytes -= removed * value.len();
            *self.page_base.get_mut() = 0;
        }
    }
}

struct BagEntry {
    key: SmallBytes,
    bucket: BagBucket,
}

struct BagShard {
    buckets: HashTable<BagEntry>,
    objects: usize,
    bytes: usize,
    row_lease: ShardLease,
    byte_lease: ShardLease,
}

impl BagShard {
    fn new() -> Self {
        Self {
            buckets: HashTable::new(),
            objects: 0,
            bytes: 0,
            row_lease: ShardLease::default(),
            byte_lease: ShardLease::default(),
        }
    }

    fn removed(&mut self, count: usize, bytes: usize, hasher: FastBuildHasher) {
        self.objects -= count;
        self.bytes -= bytes;
        let cap = self.buckets.capacity();
        if cap >= 8192 && self.buckets.len() <= cap / 4 {
            self.buckets
                .shrink_to_fit(|entry| hasher.hash_bytes(entry.key.as_slice()));
        }
    }
}

struct PooledBagShards {
    shards: Vec<AlignedShard<BagShard>>,
    shard_live: Vec<ShardLive>,
    hasher: FastBuildHasher,
}

fn bag_shard_pools() -> &'static [Mutex<Vec<PooledBagShards>>; crate::hw_limits::POOL_BUCKETS] {
    static POOLS: OnceLock<[Mutex<Vec<PooledBagShards>>; crate::hw_limits::POOL_BUCKETS]> =
        OnceLock::new();
    POOLS.get_or_init(|| std::array::from_fn(|_| Mutex::new(Vec::new())))
}

fn bag_nonpow2_pool() -> &'static Mutex<Vec<PooledBagShards>> {
    static POOL: OnceLock<Mutex<Vec<PooledBagShards>>> = OnceLock::new();
    POOL.get_or_init(|| Mutex::new(Vec::new()))
}

/// Bounded sharded multi-value table supporting ETS `bag` and `duplicate_bag`.
pub struct BagTable {
    shards: Vec<AlignedShard<BagShard>>,
    shard_hash: FastBuildHasher,
    allow_duplicates: bool,
    next_page_base: AtomicU64,
    shard_live: Vec<ShardLive>,
    row_quota: ChunkedQuota,
    byte_quota: ChunkedQuota,
    max_entries: usize,
    max_bytes: usize,
}

impl Drop for BagTable {
    fn drop(&mut self) {
        let count = self.shards.len();
        if count == 0 {
            return;
        }
        let target = if let Some(bucket_idx) = crate::hw_limits::pool_bucket_index(count) {
            let cap = crate::hw_limits::max_aux_pooled_for_bucket(count);
            if cap == 0 {
                return;
            }
            let pool_ref = &bag_shard_pools()[bucket_idx];
            let Ok(pool) = pool_ref.try_lock() else {
                return;
            };
            if pool.len() >= cap {
                return;
            }
            drop(pool);
            Some((pool_ref, cap))
        } else if count <= MAX_FALLBACK_NONPOW2_SHARDS {
            Some((bag_nonpow2_pool(), MAX_FALLBACK_POOL_ENTRIES))
        } else {
            return;
        };
        let mut shards = std::mem::take(&mut self.shards);
        let mut shard_live = std::mem::take(&mut self.shard_live);
        for (shard, live) in shards.iter_mut().zip(shard_live.iter_mut()) {
            let Ok(guard) = shard.0.get_mut() else {
                return;
            };
            guard.buckets.clear();
            if guard.buckets.capacity() >= 8192 {
                guard.buckets.shrink_to_fit(|_| 0);
            }
            guard.objects = 0;
            guard.bytes = 0;
            guard.row_lease = ShardLease::default();
            guard.byte_lease = ShardLease::default();
            *live.rows.get_mut() = 0;
            *live.bytes.get_mut() = 0;
        }
        if let Some((pool_ref, cap)) = target {
            if let Ok(mut pool) = pool_ref.try_lock() {
                if pool.len() < cap {
                    pool.push(PooledBagShards {
                        shards,
                        shard_live,
                        hasher: self.shard_hash,
                    });
                }
            }
        }
    }
}

impl BagTable {
    pub fn new(
        shards: usize,
        max_entries: usize,
        max_bytes: usize,
        allow_duplicates: bool,
    ) -> Self {
        assert!(shards > 0);
        let pooled = if let Some(bucket_idx) = crate::hw_limits::pool_bucket_index(shards) {
            bag_shard_pools()[bucket_idx]
                .try_lock()
                .ok()
                .and_then(|mut pool| pool.pop())
        } else if shards <= MAX_FALLBACK_NONPOW2_SHARDS {
            bag_nonpow2_pool()
                .try_lock()
                .ok()
                .and_then(|mut pool| {
                    pool.iter()
                        .rposition(|entry| entry.shards.len() == shards)
                        .map(|idx| pool.swap_remove(idx))
                })
        } else {
            None
        };
        let (shards_vec, shard_live, hasher) = match pooled {
            Some(p) => (p.shards, p.shard_live, p.hasher),
            None => (
                (0..shards)
                    .map(|_| AlignedShard(RwLock::new(BagShard::new())))
                    .collect(),
                (0..shards).map(|_| ShardLive::new()).collect(),
                FastBuildHasher::new(),
            ),
        };
        Self {
            shards: shards_vec,
            shard_hash: hasher,
            allow_duplicates,
            next_page_base: AtomicU64::new(1),
            shard_live,
            row_quota: ChunkedQuota::new(max_entries, shards, ROW_LEASE_CHUNK),
            byte_quota: ChunkedQuota::new(max_bytes, shards, BYTE_LEASE_CHUNK),
            max_entries,
            max_bytes,
        }
    }

    pub fn new_bag(shards: usize, max_entries: usize, max_bytes: usize) -> Self {
        Self::new(shards, max_entries, max_bytes, false)
    }

    pub fn new_duplicate_bag(shards: usize, max_entries: usize, max_bytes: usize) -> Self {
        Self::new(shards, max_entries, max_bytes, true)
    }

    pub fn allow_duplicates(&self) -> bool {
        self.allow_duplicates
    }

    pub fn limits(&self) -> (usize, usize) {
        (self.max_entries, self.max_bytes)
    }

    pub fn len(&self) -> usize {
        self.shard_live
            .iter()
            .map(|s| s.rows.load(Ordering::Acquire))
            .sum()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn used_bytes(&self) -> usize {
        self.shard_live
            .iter()
            .map(|s| s.bytes.load(Ordering::Acquire))
            .sum()
    }

    /// Split memory usage breakdown without scanning shards (`AUD-03`).
    pub fn memory_usage(&self) -> TableMemoryUsage {
        let mut live_objects = 0usize;
        let mut payload_bytes = 0usize;
        for s in &self.shard_live {
            live_objects += s.rows.load(Ordering::Acquire);
            payload_bytes += s.bytes.load(Ordering::Acquire);
        }
        let allocated_bytes_estimate = payload_bytes
            .saturating_add(live_objects.saturating_mul(PER_OBJECT_RECLAIM_BYTES))
            .saturating_add(self.shards.len().saturating_mul(128));
        TableMemoryUsage {
            payload_bytes,
            allocated_bytes_estimate,
            live_objects,
            reserved_bytes: self.max_bytes,
        }
    }

    pub fn reclamation_size(&mut self) -> (usize, usize) {
        let entries: usize = self.shard_live.iter_mut().map(|s| *s.rows.get_mut()).sum();
        let used_bytes: usize = self.shard_live.iter_mut().map(|s| *s.bytes.get_mut()).sum();
        // O(1) incremental estimate avoids scanning millions of buckets on Actor exit (AUD-03/05).
        let slots = self
            .shards
            .iter_mut()
            .map(|s| {
                s.0.get_mut()
                    .unwrap_or_else(|p| p.into_inner())
                    .buckets
                    .capacity()
            })
            .sum::<usize>()
            .saturating_add(entries);
        let bytes = used_bytes.saturating_add(entries.saturating_mul(PER_OBJECT_RECLAIM_BYTES));
        (slots, bytes)
    }

    #[inline(always)]
    fn hash_and_shard(&self, key: &[u8]) -> (u64, usize) {
        let hash = self.shard_hash.hash_bytes(key);
        let shard = self.shard_hash.shard_from_hash(hash, self.shards.len());
        (hash, shard)
    }

    fn reclaim_leases(&self) {
        for shard in &self.shards {
            let mut map = shard.0.write().unwrap_or_else(|e| e.into_inner());
            let BagShard {
                row_lease,
                byte_lease,
                ..
            } = &mut *map;
            self.row_quota.flush(row_lease);
            self.byte_quota.flush(byte_lease);
        }
    }

    /// Insert `(key, value)`. Returns `Ok(false)` in `bag` mode if an identical
    /// `(key, value)` pair already exists; otherwise `Ok(true)`.
    pub fn insert(&self, key: Box<[u8]>, value: Box<[u8]>) -> Result<bool, Error> {
        self.insert_bytes(Cow::Owned(key.into_vec()), &value)
    }

    pub fn insert_bytes(&self, key: Cow<'_, [u8]>, value: &[u8]) -> Result<bool, Error> {
        if value.len() > self.max_bytes {
            return Err(Error::ByteLimit);
        }
        let (hash, shard_idx) = self.hash_and_shard(key.as_ref());
        let hasher = self.shard_hash;
        let mut owned_key = Some(key);
        for attempt in 0..3 {
            let greedy = attempt == 0;
            let mut map = self.shards[shard_idx]
                .0
                .write()
                .unwrap_or_else(|e| e.into_inner());
            let key_ref = owned_key.as_deref().unwrap();
            let BagShard {
                buckets,
                objects,
                bytes,
                row_lease,
                byte_lease,
            } = &mut *map;
            let add_bytes = match buckets.entry(
                hash,
                |entry| entry.key.eq_slice(key_ref),
                |entry| hasher.hash_bytes(entry.key.as_slice()),
            ) {
                HashTableEntry::Occupied(mut occ) => {
                    if !self.allow_duplicates && occ.get().bucket.contains(value) {
                        return Ok(false);
                    }
                    let add_bytes = value.len();
                    if self.row_quota.try_take(row_lease, 1, greedy).is_err() {
                        drop(map);
                        if attempt < 2 {
                            self.reclaim_leases();
                            continue;
                        }
                        return Err(Error::Full);
                    }
                    if self.byte_quota.try_take(byte_lease, add_bytes, greedy).is_err() {
                        self.row_quota.release(row_lease, 1);
                        drop(map);
                        if attempt < 2 {
                            self.reclaim_leases();
                            continue;
                        }
                        return Err(Error::ByteLimit);
                    }
                    occ.get_mut().bucket.push(
                        SmallBytes::from_slice(value),
                        self.allow_duplicates,
                        hasher,
                    );
                    add_bytes
                }
                HashTableEntry::Vacant(vac) => {
                    let add_bytes = key_ref
                        .len()
                        .checked_add(value.len())
                        .ok_or(Error::ByteLimit)?;
                    if add_bytes > self.max_bytes {
                        return Err(Error::ByteLimit);
                    }
                    if self.row_quota.try_take(row_lease, 1, greedy).is_err() {
                        drop(map);
                        if attempt < 2 {
                            self.reclaim_leases();
                            continue;
                        }
                        return Err(Error::Full);
                    }
                    if self.byte_quota.try_take(byte_lease, add_bytes, greedy).is_err() {
                        self.row_quota.release(row_lease, 1);
                        drop(map);
                        if attempt < 2 {
                            self.reclaim_leases();
                            continue;
                        }
                        return Err(Error::ByteLimit);
                    }
                    vac.insert(BagEntry {
                        key: SmallBytes::from_cow(owned_key.take().unwrap()),
                        bucket: BagBucket::with_first(SmallBytes::from_slice(value)),
                    });
                    add_bytes
                }
            };
            *objects += 1;
            *bytes += add_bytes;
            self.shard_live[shard_idx]
                .rows
                .store(*objects, Ordering::Release);
            self.shard_live[shard_idx]
                .bytes
                .store(*bytes, Ordering::Release);
            drop(map);
            return Ok(true);
        }
        unreachable!()
    }

    /// Return all values stored under `key` (bounded by `max_bytes` total payload
    /// and `DEFAULT_LOOKUP_MAX_ITEMS` item cap checked BEFORE allocating output `Vec`).
    pub fn preview_key(
        &self,
        key: &[u8],
        cursor: u64,
        limit: usize,
    ) -> Option<(Option<u64>, Vec<crate::snapshots::RowPreview>)> {
        let (hash, shard_idx) = self.hash_and_shard(key);
        let map = self.shards[shard_idx].0.try_read().ok()?;
        let Some(entry) = map.buckets.find(hash, |e| e.key.eq_slice(key)) else {
            return Some((None, Vec::new()));
        };
        let bucket = &entry.bucket;
        let start = usize::try_from(cursor).ok()?.min(bucket.items.len());
        let end = start
            .saturating_add(limit.clamp(1, 64))
            .min(bucket.items.len());
        let rows = (start..end)
            .map(|i| crate::snapshots::RowPreview::from_slices(key, bucket.items.at(i)))
            .collect();
        Some(((end < bucket.items.len()).then_some(end as u64), rows))
    }

    pub fn lookup(&self, key: &[u8], max_bytes: usize) -> Result<Vec<SmallBytes>, Error> {
        self.lookup_budgeted(
            key,
            LookupBudget {
                max_items: DEFAULT_LOOKUP_MAX_ITEMS,
                max_bytes,
            },
        )
    }

    /// Dual item-count + byte-budget lookup checked BEFORE allocating output `Vec` (`AUD-03`).
    pub fn lookup_budgeted(
        &self,
        key: &[u8],
        budget: LookupBudget,
    ) -> Result<Vec<SmallBytes>, Error> {
        let (hash, shard_idx) = self.hash_and_shard(key);
        let map = self.shards[shard_idx]
            .0
            .read()
            .unwrap_or_else(|e| e.into_inner());
        let Some(entry) = map.buckets.find(hash, |e| e.key.eq_slice(key)) else {
            return Ok(Vec::new());
        };
        let bucket = &entry.bucket;
        if bucket.items.len() > budget.max_items {
            return Err(Error::Full);
        }
        if bucket.value_bytes > budget.max_bytes {
            return Err(Error::ByteLimit);
        }
        let out = match &bucket.items {
            BagItems::One(v) => vec![v.clone()],
            BagItems::List(items) => items.clone(),
            BagItems::Indexed(set) => set.iter().cloned().collect(),
            BagItems::DupIndexed(dup) => dup.items.clone(),
        };
        Ok(out)
    }

    pub fn lookup_for_each<E>(
        &self,
        key: &[u8],
        max_bytes: usize,
        mut f: impl FnMut(&SmallBytes) -> Result<(), E>,
    ) -> Result<usize, Result<Error, E>> {
        let (hash, shard_idx) = self.hash_and_shard(key);
        let map = self.shards[shard_idx]
            .0
            .read()
            .unwrap_or_else(|e| e.into_inner());
        let Some(entry) = map.buckets.find(hash, |e| e.key.eq_slice(key)) else {
            return Ok(0);
        };
        let bucket = &entry.bucket;
        let len = bucket.items.len();
        if len > DEFAULT_LOOKUP_MAX_ITEMS {
            return Err(Ok(Error::Full));
        }
        if bucket.value_bytes > max_bytes {
            return Err(Ok(Error::ByteLimit));
        }
        match &bucket.items {
            BagItems::One(v) => {
                f(v).map_err(Err)?;
            }
            BagItems::List(items) => {
                for v in items {
                    f(v).map_err(Err)?;
                }
            }
            BagItems::Indexed(set) => {
                for v in set.iter() {
                    f(v).map_err(Err)?;
                }
            }
            BagItems::DupIndexed(dup) => {
                for v in &dup.items {
                    f(v).map_err(Err)?;
                }
            }
        }
        Ok(len)
    }

    /// Version-bound paginated lookup for a single key (`AUD-03`).
    /// Cursor `0` starts at index `0`; returned cursor `0` signals completion.
    /// If the bucket was mutated between pages, returns `Err(Error::VersionExhausted)`.
    pub fn lookup_page(
        &self,
        key: &[u8],
        cursor: u64,
        limit: usize,
        max_bytes: usize,
    ) -> Result<BagLookupPage, Error> {
        if limit == 0 {
            return Ok((cursor, Vec::new()));
        }
        let (hash, shard_idx) = self.hash_and_shard(key);
        let map = self.shards[shard_idx]
            .0
            .read()
            .unwrap_or_else(|e| e.into_inner());
        let Some(entry) = map.buckets.find(hash, |e| e.key.eq_slice(key)) else {
            return if cursor == 0 {
                Ok((0, Vec::new()))
            } else {
                Err(Error::VersionExhausted)
            };
        };
        let bucket = &entry.bucket;
        let mut base = bucket.page_base.load(Ordering::Relaxed);
        let offset = if cursor == 0 {
            0
        } else {
            cursor
                .checked_sub(base)
                .and_then(|n| usize::try_from(n).ok())
                .filter(|&n| base != 0 && n > 0 && n < bucket.items.len())
                .ok_or(Error::VersionExhausted)?
        };
        let cap = limit.min(bucket.items.len() - offset);
        let mut out = Vec::with_capacity(cap);
        let mut remaining = max_bytes;
        let mut consumed = 0usize;
        for i in offset..offset + cap {
            let val = bucket.items.at(i);
            if val.len() > remaining {
                if out.is_empty() {
                    return Err(Error::ByteLimit);
                }
                break;
            }
            remaining -= val.len();
            out.push(val.to_arc());
            consumed += 1;
        }
        let next_offset = offset + consumed;
        let next_cursor = if next_offset < bucket.items.len() {
            if base == 0 {
                let candidate = self
                    .next_page_base
                    .try_update(Ordering::Relaxed, Ordering::Relaxed, |value| {
                        value.checked_add(bucket.items.len() as u64)
                    })
                    .map_err(|_| Error::VersionExhausted)?;
                base = match bucket.page_base.compare_exchange(
                    0,
                    candidate,
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                ) {
                    Ok(_) => candidate,
                    Err(installed) => installed,
                };
            }
            base + next_offset as u64
        } else {
            0
        };
        Ok((next_cursor, out))
    }

    pub fn contains(&self, key: &[u8], value: &[u8]) -> bool {
        let (hash, shard_idx) = self.hash_and_shard(key);
        let map = self.shards[shard_idx]
            .0
            .read()
            .unwrap_or_else(|e| e.into_inner());
        map.buckets
            .find(hash, |e| e.key.eq_slice(key))
            .is_some_and(|entry| entry.bucket.contains(value))
    }

    pub fn count(&self, key: &[u8]) -> usize {
        let (hash, shard_idx) = self.hash_and_shard(key);
        let map = self.shards[shard_idx]
            .0
            .read()
            .unwrap_or_else(|e| e.into_inner());
        map.buckets
            .find(hash, |e| e.key.eq_slice(key))
            .map_or(0, |entry| entry.bucket.items.len())
    }

    /// Delete `key` and all of its associated values. Returns number of removed values.
    pub fn delete_key(&self, key: &[u8]) -> usize {
        let (hash, shard_idx) = self.hash_and_shard(key);
        let removed = {
            let mut map = self.shards[shard_idx]
                .0
                .write()
                .unwrap_or_else(|e| e.into_inner());
            let Ok(occ) = map.buckets.find_entry(hash, |e| e.key.eq_slice(key)) else {
                return 0;
            };
            let (entry, _) = occ.remove();
            let count = entry.bucket.items.len();
            let freed = entry.key.len() + entry.bucket.value_bytes;
            map.removed(count, freed, self.shard_hash);
            let live_objects = map.objects;
            let live_bytes = map.bytes;
            let BagShard {
                row_lease,
                byte_lease,
                ..
            } = &mut *map;
            self.row_quota.release(row_lease, count);
            self.byte_quota.release(byte_lease, freed);
            self.shard_live[shard_idx]
                .rows
                .store(live_objects, Ordering::Release);
            self.shard_live[shard_idx]
                .bytes
                .store(live_bytes, Ordering::Release);
            (count, entry)
        };
        let (count, entry) = removed;
        drop(entry);
        count
    }

    /// Delete all occurrences of `(key, value)` (matching Erlang `ets:delete_object/2`).
    /// Returns number of removed occurrences.
    pub fn delete_object(&self, key: &[u8], value: &[u8]) -> usize {
        let (hash, shard_idx) = self.hash_and_shard(key);
        let mut removed_entry: Option<BagEntry> = None;
        let mut removed_vals: Vec<SmallBytes> = Vec::new();
        {
            let mut map = self.shards[shard_idx]
                .0
                .write()
                .unwrap_or_else(|e| e.into_inner());
            if let Ok(mut occ) = map.buckets.find_entry(hash, |e| e.key.eq_slice(key)) {
                occ
                    .get_mut()
                    .bucket
                    .remove_matching(value, &mut removed_vals);
                if occ.get().bucket.items.len() == 0 {
                    let (entry, _) = occ.remove();
                    removed_entry = Some(entry);
                }
            }
            let count = removed_vals.len();
            if count > 0 {
                let freed =
                    removed_entry.as_ref().map_or(0, |e| e.key.len()) + count * value.len();
                map.removed(count, freed, self.shard_hash);
                let live_objects = map.objects;
                let live_bytes = map.bytes;
                let BagShard {
                    row_lease,
                    byte_lease,
                    ..
                } = &mut *map;
                self.row_quota.release(row_lease, count);
                self.byte_quota.release(byte_lease, freed);
                self.shard_live[shard_idx]
                    .rows
                    .store(live_objects, Ordering::Release);
                self.shard_live[shard_idx]
                    .bytes
                    .store(live_bytes, Ordering::Release);
            }
        }
        let count = removed_vals.len();
        drop(removed_entry);
        drop(removed_vals);
        count
    }

    pub fn clear(&self) -> usize {
        let (total, detached) = self.clear_detached();
        drop(detached);
        total
    }

    /// Detach all shard maps so large clears can be dropped on the background Reclaimer (`AUD-05`).
    pub fn clear_detached(&self) -> (usize, Vec<Box<dyn std::any::Any + Send>>) {
        let mut total_removed = 0usize;
        let mut detached: Vec<Box<dyn std::any::Any + Send>> = Vec::new();
        for (shard_idx, shard) in self.shards.iter().enumerate() {
            let old = {
                let mut map = shard.0.write().unwrap_or_else(|e| e.into_inner());
                let old = std::mem::replace(&mut *map, BagShard::new());
                self.row_quota
                    .release_global(old.objects + old.row_lease.credit);
                self.byte_quota
                    .release_global(old.bytes + old.byte_lease.credit);
                self.shard_live[shard_idx].rows.store(0, Ordering::Release);
                self.shard_live[shard_idx].bytes.store(0, Ordering::Release);
                old
            };
            if old.buckets.capacity() == 0 {
                continue;
            }
            total_removed += old.objects;
            detached.push(Box::new(old));
        }
        (total_removed, detached)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn b(s: &[u8]) -> Box<[u8]> {
        s.into()
    }

    #[test]
    fn paged_lookup_rejects_cursor_after_key_recreation_or_clear() {
        let bag = BagTable::new_bag(1, usize::MAX, usize::MAX);
        for clear in [false, true] {
            for value in [b"a", b"b", b"c"] {
                bag.insert(b(b"k"), b(value)).unwrap();
            }
            let (cursor, _) = bag.lookup_page(b"k", 0, 1, 16).unwrap();
            if clear {
                bag.clear();
            } else {
                bag.delete_key(b"k");
            }
            for value in [b"d", b"e", b"f"] {
                bag.insert(b(b"k"), b(value)).unwrap();
            }
            let (_, page) = bag.lookup_page(b"k", 0, 1, 16).unwrap();
            assert_eq!(page[0].as_ref(), b"d");
            assert_eq!(
                bag.lookup_page(b"k", cursor, 1, 16),
                Err(Error::VersionExhausted)
            );
            bag.clear();
        }
    }

    #[test]
    fn promoted_bucket_keeps_membership_and_pages_through_shrink_and_reuse() {
        let bag = BagTable::new_bag(1, 128, 4096);
        for n in 0..80u8 {
            assert!(bag.insert(b(b"x"), b(&[n])).unwrap());
        }
        let (old_cursor, _) = bag.lookup_page(b"x", 0, 4, 16).unwrap();
        for n in 0..75u8 {
            assert_eq!(bag.delete_object(b"x", &[n]), 1);
        }
        assert_eq!(
            bag.lookup_page(b"x", old_cursor, 4, 16),
            Err(Error::VersionExhausted)
        );
        for n in 0..30u8 {
            assert!(bag.insert(b(b"x"), b(&[n])).unwrap());
        }
        for n in 75..80u8 {
            assert!(!bag.insert(b(b"x"), b(&[n])).unwrap());
        }
        let mut all = Vec::new();
        let mut cursor = 0;
        loop {
            let (next, page) = bag.lookup_page(b"x", cursor, 3, 8).unwrap();
            all.extend(page.into_iter().map(|v| v[0]));
            if next == 0 {
                break;
            }
            cursor = next;
        }
        all.sort_unstable();
        assert_eq!(all, (0..30).chain(75..80).collect::<Vec<_>>());
        assert_eq!(bag.used_bytes(), 36);
    }

    #[test]
    fn bag_deduplicates_and_tracks_quotas() {
        let t = BagTable::new_bag(4, 8, 128);
        assert!(t.insert(b(b"tag"), b(b"rust")).unwrap());
        assert!(!t.insert(b(b"tag"), b(b"rust")).unwrap()); // duplicate ignored
        assert!(t.insert(b(b"tag"), b(b"cel")).unwrap());
        assert_eq!(t.len(), 2);
        assert_eq!(t.count(b"tag"), 2);
        assert!(t.contains(b"tag", b"rust"));
        assert_eq!(t.lookup(b"tag", 1024).unwrap().len(), 2);

        assert_eq!(t.delete_object(b"tag", b"rust"), 1);
        assert_eq!(t.len(), 1);
        assert!(!t.contains(b"tag", b"rust"));

        assert_eq!(t.delete_key(b"tag"), 1);
        assert_eq!(t.len(), 0);
        assert_eq!(t.used_bytes(), 0);
    }

    #[test]
    fn duplicate_bag_preserves_duplicates_and_clears() {
        let t = BagTable::new_duplicate_bag(4, 8, 128);
        assert!(t.insert(b(b"ev"), b(b"click")).unwrap());
        assert!(t.insert(b(b"ev"), b(b"click")).unwrap());
        assert!(t.insert(b(b"ev"), b(b"view")).unwrap());
        assert_eq!(t.len(), 3);
        assert_eq!(t.count(b"ev"), 3);

        // delete_object removes all identical occurrences, matching ETS.
        assert_eq!(t.delete_object(b"ev", b"click"), 2);
        assert_eq!(t.len(), 1);
        assert_eq!(t.clear(), 1);
        assert_eq!(t.len(), 0);
        assert_eq!(t.used_bytes(), 0);
    }

    #[test]
    fn bag_promotes_large_bucket_to_hashset_and_reports_reclamation_overhead() {
        let mut t = BagTable::new_bag(4, 1024, 65536);
        for i in 0..64u32 {
            let v = format!("val_{i:04}");
            assert!(t.insert(b(b"hot"), b(v.as_bytes())).unwrap());
            // Re-inserting immediately must deduplicate cleanly even after index promotion (>16 items).
            assert!(!t.insert(b(b"hot"), b(v.as_bytes())).unwrap());
        }
        assert_eq!(t.count(b"hot"), 64);
        assert!(t.contains(b"hot", b"val_0000"));
        assert!(t.contains(b"hot", b"val_0063"));
        assert!(!t.contains(b"hot", b"val_9999"));

        // Empty binaries still carry non-zero reclamation overhead (P1-04).
        let mut empty_t = BagTable::new_duplicate_bag(4, 1024, 65536);
        for _ in 0..32 {
            assert!(empty_t.insert(b(b""), b(b"")).unwrap());
        }
        let (slots, bytes) = empty_t.reclamation_size();
        assert!(slots >= 32, "expected >=32 slots, got {slots}");
        assert!(
            bytes >= 32 * 32,
            "expected non-zero object overhead bytes, got {bytes}"
        );

        // Large bag reclamation size also accounts for live indexed objects.
        let (hot_slots, hot_bytes) = t.reclamation_size();
        assert!(hot_slots >= 64);
        assert!(hot_bytes > t.used_bytes());
    }

    #[test]
    fn aud03_lookup_budget_and_versioned_pagination_protect_against_empty_binary_flood() {
        let t = BagTable::new_duplicate_bag(4, 1000, 1024);
        for _ in 0..200 {
            t.insert(b(b"k"), b(b"")).unwrap();
        }
        // Item cap is enforced even when payload bytes == 0.
        assert_eq!(
            t.lookup_budgeted(
                b"k",
                LookupBudget {
                    max_items: 50,
                    max_bytes: 1024
                }
            ),
            Err(Error::Full)
        );
        let usage = t.memory_usage();
        assert_eq!(usage.live_objects, 200);
        assert!(usage.allocated_bytes_estimate >= 200 * PER_OBJECT_RECLAIM_BYTES);

        // Version-bound pagination traverses all 200 items in pages of 64.
        let mut cursor = 0u64;
        let mut collected = 0usize;
        loop {
            let (next, page) = t.lookup_page(b"k", cursor, 64, 1024).unwrap();
            collected += page.len();
            if next == 0 {
                break;
            }
            cursor = next;
        }
        assert_eq!(collected, 200);

        // Mutating the bucket invalidates an in-flight cursor cleanly instead of skipping items.
        let (mid_cursor, _) = t.lookup_page(b"k", 0, 64, 1024).unwrap();
        assert_ne!(mid_cursor, 0);
        t.insert(b(b"k"), b(b"new")).unwrap();
        assert_eq!(
            t.lookup_page(b"k", mid_cursor, 64, 1024),
            Err(Error::VersionExhausted)
        );
    }

    #[test]
    fn lookup_for_each_matches_lookup_for_bag_and_duplicate_bag() {
        for dup in [false, true] {
            let t = if dup {
                BagTable::new_duplicate_bag(4, 1024, 1024 * 1024)
            } else {
                BagTable::new_bag(4, 1024, 1024 * 1024)
            };
            for i in 0..40u64 {
                let val = format!("bag-entry-with-heap-payload-{i:04}");
                t.insert_bytes(Cow::Borrowed(b"k1"), val.as_bytes()).unwrap();
            }
            let expected = t.lookup(b"k1", usize::MAX).unwrap();
            let mut got = Vec::new();
            let n = t.lookup_for_each::<()>(b"k1", usize::MAX, |v| {
                got.push(v.clone());
                Ok(())
            }).unwrap();
            assert_eq!(n, expected.len());
            assert_eq!(got, expected);
        }
    }

    #[test]
    fn duplicate_bag_index_survives_swap_remove_and_pagination() {
        let t = BagTable::new_duplicate_bag(4, 10_000, 16 * 1024 * 1024);
        // Insert 300 entries under one key with duplicates to exercise indexed swap_remove.
        for i in 0..300u32 {
            let val = format!("dup-val-{:03}", i % 50);
            t.insert_bytes(Cow::Borrowed(b"hot"), val.as_bytes()).unwrap();
        }
        assert_eq!(t.len(), 300);
        // Delete every even value (all 6 copies each) via delete_object.
        for i in (0..50u32).step_by(2) {
            let val = format!("dup-val-{i:03}");
            let removed = t.delete_object(b"hot", val.as_bytes());
            assert_eq!(removed, 6, "expected 6 copies removed for {val}");
        }
        assert_eq!(t.len(), 150);
        // Paginate the remaining 150 entries in pages of 19 and verify exact set + count.
        let mut seen = Vec::new();
        let mut cursor = 0u64;
        loop {
            let (next, page) = t.lookup_page(b"hot", cursor, 19, 1024 * 1024).unwrap();
            if page.is_empty() { break; }
            seen.extend(page);
            if next == 0 {
                break;
            }
            cursor = next;
        }
        assert_eq!(seen.len(), 150);
        for item in &seen {
            let s = std::str::from_utf8(item).unwrap();
            let idx: u32 = s.strip_prefix("dup-val-").unwrap().parse().unwrap();
            assert_eq!(idx % 2, 1, "even value {s} survived delete_object");
        }
    }
}
