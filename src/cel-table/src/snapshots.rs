//! Per-key atomic, versioned byte snapshots for managed Actor tables.
use super::{
    ChunkedQuota, ShardLease, ShardLive, StripedReadGuard, StripedRwLock, StripedWriteGuard,
    BYTE_LEASE_CHUNK, ROW_LEASE_CHUNK,
};
use crate::fast_hash::FastBuildHasher;
use crate::small_bytes::SmallBytes;
use hashbrown::HashTable;
use std::borrow::Cow;
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Mutex, OnceLock,
};

#[repr(align(64))]
struct AlignedSnapshotShard(StripedRwLock<SnapshotShard>);

impl AlignedSnapshotShard {
    #[inline(always)]
    fn new(shard: SnapshotShard) -> Self {
        Self(StripedRwLock::new(shard))
    }

    #[inline(always)]
    fn read(&self) -> StripedReadGuard<'_, SnapshotShard> {
        self.0.read()
    }

    #[inline(always)]
    fn write(&self) -> StripedWriteGuard<'_, SnapshotShard> {
        self.0.write()
    }

    #[inline(always)]
    fn get_mut(&mut self) -> &mut SnapshotShard {
        self.0.get_mut()
    }
}

/// One owned key paired with its immutable row snapshot.
pub type KeyedRow = (Box<[u8]>, Row);
/// Next scan cursor paired with one bounded page of keyed rows.
pub type ScanPage = (u64, Vec<KeyedRow>);

#[derive(Clone, Debug)]
pub struct Row {
    /// Compare revisions of successive observations of the same key.
    pub version: u64,
    /// Compact inline/shared storage for the value bytes.
    pub bytes: SmallBytes,
}
impl Row {
    /// Read the eight-byte big-endian representation used by table counters.
    pub fn counter(&self) -> Result<i64, Error> {
        self.bytes
            .as_slice()
            .try_into()
            .map(i64::from_be_bytes)
            .map_err(|_| Error::InvalidCounter)
    }
}

/// A write precondition evaluated under the same shard lock as the mutation.
#[derive(Clone, Copy)]
pub enum Condition {
    /// Replace an existing row or insert a missing one.
    Any,
    /// Insert only if the key has no row.
    Absent,
    /// Replace only the row with this observed revision.
    Version(u64),
}

/// Errors leave the target row and both quotas unchanged.
#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    /// A new key would exceed the maximum row count.
    Full,
    /// The new sum of key and value lengths would exceed the byte limit.
    ByteLimit,
    /// The shard has assigned all available revisions.
    VersionExhausted,
    /// The counter is absent or its payload is not eight bytes.
    InvalidCounter,
    /// The requested addition would overflow a signed 64-bit integer.
    Overflow,
}

/// Dense `Vec` storage paired with a compact 4-byte `hashbrown::HashTable<u32>` index:
/// preserves O(1) point lookups/mutations, O(1) slice-based pagination (`slice_from`),
/// and stable iteration order across table growth/rehash (swap-remove on delete).
struct DenseShardMap {
    rows: Vec<(SmallBytes, Row)>,
    index: HashTable<u32>,
}

impl DenseShardMap {
    fn new() -> Self {
        Self {
            rows: Vec::new(),
            index: HashTable::new(),
        }
    }

    #[inline]
    fn len(&self) -> usize {
        self.rows.len()
    }

    #[inline]
    fn capacity(&self) -> usize {
        self.rows.capacity().max(self.index.capacity())
    }

    #[inline]
    fn get(&self, hash: u64, key: &[u8]) -> Option<&(SmallBytes, Row)> {
        let &idx = self.index.find(hash, |&i| self.rows[i as usize].0.eq_slice(key))?;
        Some(&self.rows[idx as usize])
    }

    #[inline]
    fn get_mut(&mut self, hash: u64, key: &[u8]) -> Option<&mut (SmallBytes, Row)> {
        let &idx = self.index.find(hash, |&i| self.rows[i as usize].0.eq_slice(key))?;
        Some(&mut self.rows[idx as usize])
    }

    #[inline]
    fn slice_from(&self, offset: usize) -> &[(SmallBytes, Row)] {
        self.rows.get(offset..).unwrap_or(&[])
    }

    #[inline]
    fn insert_new(&mut self, hash: u64, key: SmallBytes, row: Row, hasher: FastBuildHasher) {
        let idx = self.rows.len() as u32;
        self.rows.push((key, row));
        let rows = &self.rows;
        self.index.insert_unique(hash, idx, |&i| hasher.hash_bytes(rows[i as usize].0.as_slice()));
    }

    #[inline]
    fn remove(
        &mut self,
        hash: u64,
        key: &[u8],
        version: Option<u64>,
        hasher: FastBuildHasher,
    ) -> Option<(SmallBytes, Row)> {
        let rows = &self.rows;
        let Ok(slot) = self.index.find_entry(hash, |&i| rows[i as usize].0.eq_slice(key)) else {
            return None;
        };
        let idx = *slot.get() as usize;
        if version.is_some_and(|v| self.rows[idx].1.version != v) {
            return None;
        }
        slot.remove();
        let removed = self.rows.swap_remove(idx);
        let swapped_from = self.rows.len();
        if idx < swapped_from {
            let moved_hash = hasher.hash_bytes(self.rows[idx].0.as_slice());
            let moved_from_u32 = swapped_from as u32;
            if let Some(entry_idx) = self.index.find_mut(moved_hash, |&i| i == moved_from_u32) {
                *entry_idx = idx as u32;
            }
        }
        Some(removed)
    }

    fn clear(&mut self) {
        self.rows.clear();
        self.index.clear();
    }

    fn shrink_to_empty(&mut self, hasher: FastBuildHasher) {
        self.rows.shrink_to_fit();
        let rows = &self.rows;
        self.index.shrink_to(0, |&i| hasher.hash_bytes(rows[i as usize].0.as_slice()));
    }

    fn shrink_if_sparse(&mut self, hasher: FastBuildHasher) {
        let cap = self.capacity();
        if cap >= 8192 && self.rows.len() <= cap / 4 {
            self.rows.shrink_to_fit();
            let rows = &self.rows;
            self.index.shrink_to(rows.len(), |&i| hasher.hash_bytes(rows[i as usize].0.as_slice()));
        }
    }
}

struct SnapshotShard {
    entries: DenseShardMap,
    payload_bytes: usize,
    row_lease: ShardLease,
    byte_lease: ShardLease,
}

impl SnapshotShard {
    fn new(_hasher: FastBuildHasher) -> Self {
        Self {
            entries: DenseShardMap::new(),
            payload_bytes: 0,
            row_lease: ShardLease::default(),
            byte_lease: ShardLease::default(),
        }
    }
}

pub struct RowPreview { pub key:Vec<u8>, pub key_len:usize, pub value:Vec<u8>, pub value_len:usize }

pub struct SnapshotTable {
    shards: Vec<AlignedSnapshotShard>,
    shard_hash: FastBuildHasher,
    shard_live: Vec<ShardLive>,
    row_quota: ChunkedQuota,
    byte_quota: ChunkedQuota,
    max_entries: usize,
    max_bytes: usize,
    revisions: Vec<Revision>,
    hot_cache: Vec<HotKeyCache>,
    reclaiming: std::sync::atomic::AtomicBool,
    #[cfg(test)]
    reclaim_runs: std::sync::atomic::AtomicUsize,
    #[cfg(test)]
    reclaim_skipped: std::sync::atomic::AtomicUsize,
}

// A version is compared only for its own key. Keep independent writers
// off a global revision counter and preserve revisions across removal.
#[repr(align(64))]
struct Revision(AtomicU64);

#[inline(always)]
fn pack_hot_key(key: &[u8]) -> u64 {
    debug_assert!(key.len() <= 8);
    let mut buf = [0u8; 8];
    buf[..key.len()].copy_from_slice(key);
    u64::from_le_bytes(buf)
}

/// Cache-line-aligned wait-free seqlock caching the most recently written short key (<= 8 bytes)
/// per shard for lock-free `get_len` and `get_u64` point lookups under heavy reader/writer contention.
const HOT_KEY_SLOTS: usize = 4;

#[repr(align(64))]
struct HotKeySlot {
    /// 0 = empty; odd = writer updating; even > 0 = stable.
    seq: AtomicU64,
    key_hash: AtomicU64,
    key_word: AtomicU64,
    /// Low 8 bits = key_len (0..=8, 0xFF = invalid); upper 56 bits = value byte length.
    meta: AtomicU64,
    /// If value length == 8, raw 8 bytes stored as little-endian u64; otherwise 0.
    val_u64_le: AtomicU64,
}

impl HotKeySlot {
    fn new() -> Self {
        Self {
            seq: AtomicU64::new(0),
            key_hash: AtomicU64::new(0),
            key_word: AtomicU64::new(0),
            meta: AtomicU64::new(0xFF),
            val_u64_le: AtomicU64::new(0),
        }
    }

    #[inline(always)]
    fn publish(&self, hash: u64, key_len: usize, key_word: u64, val: &[u8]) {
        debug_assert!(key_len <= 8);
        if val.len() > (u64::MAX >> 8) as usize {
            self.invalidate_if_hash(hash);
            return;
        }
        let meta = ((val.len() as u64) << 8) | (key_len as u64);
        let val_u64_le = if val.len() == 8 {
            u64::from_le_bytes(val.try_into().unwrap())
        } else {
            0
        };
        let cur_seq = self.seq.load(Ordering::Relaxed);
        if cur_seq != 0
            && self.key_hash.load(Ordering::Relaxed) == hash
            && self.key_word.load(Ordering::Relaxed) == key_word
            && self.meta.load(Ordering::Relaxed) == meta
            && (val.len() != 8 || self.val_u64_le.load(Ordering::Relaxed) == val_u64_le)
        {
            return;
        }
        let next_odd = cur_seq.wrapping_add(1) | 1;
        self.seq.store(next_odd, Ordering::Relaxed);
        std::sync::atomic::fence(Ordering::Release);
        self.key_hash.store(hash, Ordering::Relaxed);
        self.key_word.store(key_word, Ordering::Relaxed);
        self.meta.store(meta, Ordering::Relaxed);
        self.val_u64_le.store(val_u64_le, Ordering::Relaxed);
        self.seq.store(next_odd.wrapping_add(1), Ordering::Release);
    }

    #[inline(always)]
    fn invalidate_if_hash(&self, hash: u64) {
        let cur_seq = self.seq.load(Ordering::Relaxed);
        if cur_seq == 0 || self.key_hash.load(Ordering::Relaxed) != hash {
            return;
        }
        self.invalidate_slot();
    }

    #[inline(always)]
    fn invalidate_slot(&self) {
        let cur_seq = self.seq.load(Ordering::Relaxed);
        if cur_seq == 0 {
            return;
        }
        let next_odd = cur_seq.wrapping_add(1) | 1;
        self.seq.store(next_odd, Ordering::Relaxed);
        std::sync::atomic::fence(Ordering::Release);
        self.meta.store(0xFF, Ordering::Relaxed);
        self.seq.store(next_odd.wrapping_add(1), Ordering::Release);
    }

    #[inline(always)]
    fn reset_mut(&mut self) {
        *self.seq.get_mut() = 0;
        *self.meta.get_mut() = 0xFF;
    }

    #[inline(always)]
    fn try_get(&self, hash: u64, key: &[u8]) -> Option<(usize, u64)> {
        let s1 = self.seq.load(Ordering::Acquire);
        if s1 == 0 || (s1 & 1) != 0 {
            return None;
        }
        let h = self.key_hash.load(Ordering::Relaxed);
        let kw = self.key_word.load(Ordering::Relaxed);
        let meta = self.meta.load(Ordering::Relaxed);
        let v = self.val_u64_le.load(Ordering::Relaxed);
        std::sync::atomic::fence(Ordering::Acquire);
        let s2 = self.seq.load(Ordering::Relaxed);
        if s1 != s2 {
            return None;
        }
        let klen = (meta & 0xFF) as usize;
        if h == hash && klen == key.len() && kw == pack_hot_key(key) {
            Some(((meta >> 8) as usize, v))
        } else {
            None
        }
    }
}

/// W3-06: 4-slot direct-mapped seqlock cache per shard (indexed by upper hash bits).
struct HotKeyCache {
    slots: [HotKeySlot; HOT_KEY_SLOTS],
}

impl HotKeyCache {
    fn new() -> Self {
        Self {
            slots: [
                HotKeySlot::new(),
                HotKeySlot::new(),
                HotKeySlot::new(),
                HotKeySlot::new(),
            ],
        }
    }

    #[inline(always)]
    fn slot_index(hash: u64) -> usize {
        ((hash >> 32) as usize) & (HOT_KEY_SLOTS - 1)
    }

    #[inline(always)]
    fn publish(&self, hash: u64, key_len: usize, key_word: u64, val: &[u8]) {
        self.slots[Self::slot_index(hash)].publish(hash, key_len, key_word, val);
    }

    #[inline(always)]
    fn invalidate_if_hash(&self, hash: u64) {
        self.slots[Self::slot_index(hash)].invalidate_if_hash(hash);
    }

    #[inline(always)]
    fn invalidate_all(&self) {
        for slot in &self.slots {
            slot.invalidate_slot();
        }
    }

    #[inline(always)]
    fn reset_mut(&mut self) {
        for slot in &mut self.slots {
            slot.reset_mut();
        }
    }

    #[inline(always)]
    fn try_get(&self, hash: u64, key: &[u8]) -> Option<(usize, u64)> {
        if key.len() > 8 {
            return None;
        }
        self.slots[Self::slot_index(hash)].try_get(hash, key)
    }
}

impl RowPreview {
    pub(crate) fn from_slices(key:&[u8],value:&[u8])->Self{
        Self{key:key[..key.len().min(32)].to_vec(),key_len:key.len(),
            value:value[..value.len().min(32)].to_vec(),value_len:value.len()}
    }
}
impl SnapshotTable {
    /// Allocate the shard headers. Storage for rows is allocated on demand.
    pub fn new(shards: usize, entries: usize, max_bytes: usize) -> Self {
        assert!(shards > 0);
        if let Some(bucket_idx) = crate::hw_limits::pool_bucket_index(shards) {
            let pool_ref = &snapshot_shard_pools()[bucket_idx];
            if let Some(pooled) = pool_ref.try_lock().ok().and_then(|mut g| g.pop()) {
                return Self {
                    shards: pooled.shards,
                    shard_hash: pooled.shard_hash,
                    shard_live: pooled.shard_live,
                    row_quota: ChunkedQuota::new(entries, shards, ROW_LEASE_CHUNK),
                    byte_quota: ChunkedQuota::new(max_bytes, shards, BYTE_LEASE_CHUNK),
                    max_entries: entries,
                    max_bytes,
                    revisions: pooled.revisions,
                    hot_cache: pooled.hot_cache,
                            reclaiming: std::sync::atomic::AtomicBool::new(false),
                    #[cfg(test)]
                    reclaim_runs: std::sync::atomic::AtomicUsize::new(0),
                    #[cfg(test)]
                    reclaim_skipped: std::sync::atomic::AtomicUsize::new(0),
                };
            }
        }
        let shard_hash = FastBuildHasher::new();
        Self {
            shards: (0..shards)
                .map(|_| AlignedSnapshotShard::new(SnapshotShard::new(shard_hash)))
                .collect(),
            shard_hash,
            shard_live: (0..shards).map(|_| ShardLive::new()).collect(),
            row_quota: ChunkedQuota::new(entries, shards, ROW_LEASE_CHUNK),
            byte_quota: ChunkedQuota::new(max_bytes, shards, BYTE_LEASE_CHUNK),
            max_entries: entries,
            max_bytes,
            revisions: (0..shards).map(|_| Revision(AtomicU64::new(0))).collect(),
            hot_cache: (0..shards).map(|_| HotKeyCache::new()).collect(),
            reclaiming: std::sync::atomic::AtomicBool::new(false),
            #[cfg(test)]
            reclaim_runs: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(test)]
            reclaim_skipped: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    #[inline(always)]
    #[allow(dead_code)]
    fn shard(&self, key: &[u8]) -> usize {
        let hash = self.shard_hash.hash_bytes(key);
        self.shard_hash.shard_from_hash(hash, self.shards.len())
    }

    /// Return the configured maximum number of rows and total key/value bytes.
    pub fn limits(&self) -> (usize, usize) {
        (self.max_entries, self.max_bytes)
    }

    /// Number of admitted rows at the time of the read.
    pub fn len(&self) -> usize {
        self.shard_live
            .iter()
            .map(|s| s.rows.load(Ordering::Acquire))
            .sum()
    }

    /// Returns true when no rows are admitted.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Bucket capacity and resident logical payload after the caller detaches
    /// the table. A once-large table may still own buckets after its last erase.
    pub fn reclamation_size(&mut self) -> (usize, usize) {
        let slots = self
            .shards
            .iter_mut()
            .map(|shard| {
                let s = shard.get_mut();
                s.entries.capacity()
            })
            .sum();
        let bytes = self
            .shard_live
            .iter_mut()
            .map(|s| *s.bytes.get_mut())
            .sum();
        (slots, bytes)
    }

    /// Only the Arc is copied under the read lock. The caller can copy or decode later.
    pub fn get(&self, key: &[u8]) -> Option<Row> {
        let hash = self.shard_hash.hash_bytes(key);
        let shard = self.shard_hash.shard_from_hash(hash, self.shards.len());
        self.shards[shard].read()
            .entries
            .get(hash, key)
            .map(|(_, row)| row.clone())
    }

    /// Zero-clone point lookup returning the value byte length directly under the shard read lock.
    #[inline]
    pub fn get_len(&self, key: &[u8]) -> Option<usize> {
        let hash = self.shard_hash.hash_bytes(key);
        let shard = self.shard_hash.shard_from_hash(hash, self.shards.len());
        if let Some((len, _)) = self.hot_cache[shard].try_get(hash, key) {
            return Some(len);
        }
        self.shards[shard].read()
            .entries
            .get(hash, key)
            .map(|(_, row)| row.bytes.len())
    }

    /// Zero-clone point lookup decoding an 8-byte integer value directly under the shard read lock.
    /// Returns `None` if key is missing, or `Some((byte_len, decoded_if_8))`.
    #[inline]
    pub fn get_u64(&self, key: &[u8], little: bool) -> Option<(usize, u64)> {
        let hash = self.shard_hash.hash_bytes(key);
        let shard = self.shard_hash.shard_from_hash(hash, self.shards.len());
        if let Some((len, val_le)) = self.hot_cache[shard].try_get(hash, key) {
            let val = if len == 8 {
                if little { val_le } else { val_le.swap_bytes() }
            } else {
                0
            };
            return Some((len, val));
        }
        self.shards[shard].read()
            .entries
            .get(hash, key)
            .map(|(_, row)| {
                let bytes = row.bytes.as_slice();
                let val = if bytes.len() == 8 {
                    let arr: [u8; 8] = bytes.try_into().unwrap();
                    if little { u64::from_le_bytes(arr) } else { u64::from_be_bytes(arr) }
                } else {
                    0
                };
                (bytes.len(), val)
            })
    }

    // Caller holds this shard's write lock.
    fn next_version(&self, shard: usize) -> Result<u64, Error> {
        self.revisions[shard]
            .0
            .load(Ordering::Relaxed)
            .checked_add(1)
            .ok_or(Error::VersionExhausted)
    }

    /// Current logical key+value bytes admitted across all shards.
    pub fn used_bytes(&self) -> usize {
        self.shard_live
            .iter()
            .map(|s| s.bytes.load(Ordering::Acquire))
            .sum()
    }

    /// W3-03: Single-flight lease reclamation to prevent stop-the-world write-lock storms.
    fn reclaim_leases(&self) {
        if self
            .reclaiming
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
            .is_err()
        {
            #[cfg(test)]
            self.reclaim_skipped.fetch_add(1, Ordering::Relaxed);
            std::thread::yield_now();
            return;
        }
        #[cfg(test)]
        self.reclaim_runs.fetch_add(1, Ordering::Release);
        struct ResetGuard<'a>(&'a std::sync::atomic::AtomicBool);
        impl Drop for ResetGuard<'_> {
            fn drop(&mut self) {
                self.0.store(false, Ordering::Release);
            }
        }
        let _guard = ResetGuard(&self.reclaiming);
        for shard in &self.shards {
            let mut guard = shard.write();
            if guard.row_lease.credit > 0 {
                self.row_quota.flush(&mut guard.row_lease);
            }
            if guard.byte_lease.credit > 0 {
                self.byte_quota.flush(&mut guard.byte_lease);
            }
        }
    }

    /// Return false on a condition mismatch. An admission error preserves the old row.
    pub fn put(
        &self,
        key: Box<[u8]>,
        bytes: Box<[u8]>,
        condition: Condition,
    ) -> Result<bool, Error> {
        self.put_bytes(Cow::Owned(key.into_vec()), &bytes, condition)
    }

    /// Overwrite from a borrowed payload. The map takes ownership of the key only
    /// on insertion. Passing a slice borrows it until then; an owned Vec can move.
    pub fn put_bytes(
        &self,
        key: Cow<'_, [u8]>,
        bytes: &[u8],
        condition: Condition,
    ) -> Result<bool, Error> {
        if bytes.len() > self.max_bytes {
            return Err(Error::ByteLimit);
        }
        let mut owned_key = Some(key);
        let key_ref = owned_key.as_deref().unwrap();
        let hot_key = (key_ref.len() <= 8).then(|| (key_ref.len(), pack_hot_key(key_ref)));
        let hash = self.shard_hash.hash_bytes(key_ref);
        let shard_idx = self.shard_hash.shard_from_hash(hash, self.shards.len());
        for attempt in 0..3 {
            let greedy = attempt == 0;
            let mut guard = self.shards[shard_idx].write();
            let SnapshotShard {
                entries,
                payload_bytes,
                row_lease,
                byte_lease,
            } = &mut *guard;
            // Every shard uses the same FastBuildHasher seed as shard selection.
            let key_slice = owned_key.as_deref().unwrap();
            let hasher = self.shard_hash;
            let mut retry = false;
            let mut deferred_err = None;
            let (version, retired) = match entries.get_mut(hash, key_slice) {
                Some((_, row)) => {
                    match condition {
                        Condition::Absent => return Ok(false),
                        Condition::Version(n) if row.version != n => return Ok(false),
                        _ => {}
                    }
                    let version = self.next_version(shard_idx)?;
                    let old_len = row.bytes.len();
                    if bytes.len() > old_len {
                        let delta = bytes.len() - old_len;
                        if delta > self.max_bytes {
                            return Err(Error::ByteLimit);
                        }
                        if self.byte_quota.try_take(byte_lease, delta, greedy).is_err() {
                            retry = true;
                            deferred_err = Some(Error::ByteLimit);
                            (0, None)
                        } else {
                            let retired = Some(std::mem::replace(&mut row.bytes, SmallBytes::from_slice(bytes)));
                            row.version = version;
                            *payload_bytes += delta;
                            (version, retired)
                        }
                    } else {
                        self.byte_quota.release(byte_lease, old_len - bytes.len());
                        let retired = if old_len == bytes.len() && row.bytes.try_overwrite_in_place(bytes) {
                            None
                        } else {
                            Some(std::mem::replace(&mut row.bytes, SmallBytes::from_slice(bytes)))
                        };
                        row.version = version;
                        *payload_bytes -= old_len - bytes.len();
                        (version, retired)
                    }
                }
                None => {
                    if matches!(condition, Condition::Version(_)) {
                        return Ok(false);
                    }
                    let added = bytes
                        .len()
                        .checked_add(owned_key.as_deref().unwrap().len())
                        .ok_or(Error::ByteLimit)?;
                    if added > self.max_bytes {
                        return Err(Error::ByteLimit);
                    }
                    let version = self.next_version(shard_idx)?;
                    if self.row_quota.try_take(row_lease, 1, greedy).is_err() {
                        retry = true;
                        deferred_err = Some(Error::Full);
                        (0, None)
                    } else if self.byte_quota.try_take(byte_lease, added, greedy).is_err() {
                        self.row_quota.release(row_lease, 1);
                        retry = true;
                        deferred_err = Some(Error::ByteLimit);
                        (0, None)
                    } else {
                        entries.insert_new(
                            hash,
                            SmallBytes::from_cow(owned_key.take().unwrap()),
                            Row {
                                version,
                                bytes: SmallBytes::from_slice(bytes),
                            },
                            hasher,
                        );
                        *payload_bytes += added;
                        (version, None)
                    }
                }
            };
            if retry {
                drop(guard);
                if attempt < 2 {
                    self.reclaim_leases();
                    continue;
                }
                return Err(deferred_err.unwrap());
            }
            self.revisions[shard_idx]
                .0
                .store(version, Ordering::Relaxed);
            self.shard_live[shard_idx]
                .rows
                .store(entries.len(), Ordering::Release);
            self.shard_live[shard_idx]
                .bytes
                .store(*payload_bytes, Ordering::Release);
            if let Some((klen, kword)) = hot_key {
                self.hot_cache[shard_idx].publish(hash, klen, kword, bytes);
            }
            drop(guard);
            drop(retired);
            return Ok(true);
        }
        unreachable!()
    }

    /// Delete a matching key. Supplying a revision also checks for intervening writes.
    pub fn remove(&self, key: &[u8], version: Option<u64>) -> bool {
        let hash = self.shard_hash.hash_bytes(key);
        let shard_idx = self.shard_hash.shard_from_hash(hash, self.shards.len());
        let removed = {
            let mut shard = self.shards[shard_idx].write();
            let Some((owned_key, row)) = shard
                .entries
                .remove(hash, key, version, self.shard_hash)
            else {
                return false;
            };
            let bytes = owned_key.len() + row.bytes.len();
            shard.payload_bytes -= bytes;
            let live_rows = shard.entries.len();
            let live_bytes = shard.payload_bytes;
            let SnapshotShard {
                entries,
                row_lease,
                byte_lease,
                ..
            } = &mut *shard;
            self.row_quota.release(row_lease, 1);
            self.byte_quota.release(byte_lease, bytes);
            self.shard_live[shard_idx]
                .rows
                .store(live_rows, Ordering::Release);
            self.shard_live[shard_idx]
                .bytes
                .store(live_bytes, Ordering::Release);
            self.hot_cache[shard_idx].invalidate_if_hash(hash);
            entries.shrink_if_sparse(self.shard_hash);
            (owned_key, row)
        };
        drop(removed);
        true
    }

    /// Remove every entry across all shards, dropping storage outside shard locks.
    pub fn clear(&self) -> usize {
        let (total, detached) = self.clear_detached();
        drop(detached);
        total
    }

    /// Detach all shard maps + key rings so large clears can be dropped off Actor worker threads (`AUD-05`).
    pub fn clear_detached(&self) -> (usize, Vec<Box<dyn std::any::Any + Send>>) {
        let mut total = 0usize;
        let mut detached: Vec<Box<dyn std::any::Any + Send>> = Vec::new();
        for (shard_idx, shard) in self.shards.iter().enumerate() {
            let old = {
                let mut guard = shard.write();
                let old = std::mem::replace(&mut *guard, SnapshotShard::new(self.shard_hash));
                self.row_quota
                    .release_global(old.entries.len() + old.row_lease.credit);
                self.byte_quota
                    .release_global(old.payload_bytes + old.byte_lease.credit);
                self.shard_live[shard_idx].rows.store(0, Ordering::Release);
                self.shard_live[shard_idx].bytes.store(0, Ordering::Release);
                self.hot_cache[shard_idx].invalidate_all();
                old
            };
            total += old.entries.len();
            if old.entries.capacity() == 0 {
                continue;
            }
            detached.push(Box::new(old));
        }
        (total, detached)
    }

    /// Strict O(K)-per-page, O(N)-total shard-by-shard cursor scan via dense key ring (`AUD-04`).
    /// Cursor 0 starts at shard 0; a returned cursor of 0 indicates scan completion.
    pub fn scan(&self, cursor: u64, limit: usize, max_bytes: usize) -> Result<ScanPage, Error> {
        if limit == 0 {
            return Ok((cursor, Vec::new()));
        }
        let shards = self.shards.len() as u64;
        let mut shard_idx = (cursor % shards) as usize;
        let mut offset = usize::try_from(cursor / shards).unwrap_or(usize::MAX);
        let encode = |shard: usize, offset: usize| {
            (offset as u64)
                .checked_mul(shards)
                .and_then(|n| n.checked_add(shard as u64))
                .ok_or(Error::Overflow)
        };
        let mut out = Vec::with_capacity(limit.min(256));
        let mut remaining = max_bytes;
        while shard_idx < self.shards.len() && out.len() < limit {
            if offset == 0 && self.shard_live[shard_idx].rows.load(Ordering::Acquire) == 0 {
                shard_idx += 1;
                continue;
            }
            let shard = self.shards[shard_idx].read();
            let total_in_shard = shard.entries.len();
            let mut consumed = 0usize;
            if offset < total_in_shard {
                for (key, row) in shard.entries.slice_from(offset).iter().take(limit - out.len()) {
                    let entry_bytes = key.len() + row.bytes.len();
                    if entry_bytes > remaining {
                        if out.is_empty() {
                            return Err(Error::ByteLimit);
                        }
                        let next = encode(shard_idx, offset + consumed)?;
                        return Ok((next, out));
                    }
                    remaining -= entry_bytes;
                    out.push((key.to_boxed(), row.clone()));
                    consumed += 1;
                }
            }
            if offset + consumed < total_in_shard {
                let next_cursor = encode(shard_idx, offset + consumed)?;
                return Ok((next_cursor, out));
            }
            shard_idx += 1;
            offset = 0;
        }
        let next_cursor = if shard_idx < self.shards.len() {
            shard_idx as u64
        } else {
            0
        };
        Ok((next_cursor, out))
    }

    pub fn scan_small(
        &self,
        cursor: u64,
        limit: usize,
        max_bytes: usize,
    ) -> Result<(u64, Vec<(SmallBytes, SmallBytes)>), Error> {
        if limit == 0 {
            return Ok((cursor, Vec::new()));
        }
        let shards = self.shards.len() as u64;
        let mut shard_idx = (cursor % shards) as usize;
        let mut offset = usize::try_from(cursor / shards).unwrap_or(usize::MAX);
        let encode = |shard: usize, offset: usize| {
            (offset as u64)
                .checked_mul(shards)
                .and_then(|n| n.checked_add(shard as u64))
                .ok_or(Error::Overflow)
        };
        let mut out = Vec::with_capacity(limit.min(256));
        let mut remaining = max_bytes;
        while shard_idx < self.shards.len() && out.len() < limit {
            if offset == 0 && self.shard_live[shard_idx].rows.load(Ordering::Acquire) == 0 {
                shard_idx += 1;
                continue;
            }
            let shard = self.shards[shard_idx].read();
            let total_in_shard = shard.entries.len();
            let mut consumed = 0usize;
            if offset < total_in_shard {
                for (key, row) in shard.entries.slice_from(offset).iter().take(limit - out.len()) {
                    let entry_bytes = key.len() + row.bytes.len();
                    if entry_bytes > remaining {
                        if out.is_empty() {
                            return Err(Error::ByteLimit);
                        }
                        let next = encode(shard_idx, offset + consumed)?;
                        return Ok((next, out));
                    }
                    remaining -= entry_bytes;
                    out.push((key.clone(), row.bytes.clone()));
                    consumed += 1;
                }
            }
            if offset + consumed < total_in_shard {
                let next_cursor = encode(shard_idx, offset + consumed)?;
                return Ok((next_cursor, out));
            }
            shard_idx += 1;
            offset = 0;
        }
        let next_cursor = if shard_idx < self.shards.len() {
            shard_idx as u64
        } else {
            0
        };
        Ok((next_cursor, out))
    }

    pub fn scan_small_for_each<E>(
        &self,
        cursor: u64,
        limit: usize,
        max_bytes: usize,
        mut visit: impl FnMut(&SmallBytes, &SmallBytes) -> Result<(), E>,
    ) -> Result<Result<(u64, usize), Error>, E> {
        if limit == 0 {
            return Ok(Ok((cursor, 0)));
        }
        let shards = self.shards.len() as u64;
        let mut shard_idx = (cursor % shards) as usize;
        let mut offset = usize::try_from(cursor / shards).unwrap_or(usize::MAX);
        let encode = |shard: usize, offset: usize| {
            (offset as u64)
                .checked_mul(shards)
                .and_then(|n| n.checked_add(shard as u64))
                .ok_or(Error::Overflow)
        };
        let mut count = 0usize;
        let mut remaining = max_bytes;
        while shard_idx < self.shards.len() && count < limit {
            if offset == 0 && self.shard_live[shard_idx].rows.load(Ordering::Acquire) == 0 {
                shard_idx += 1;
                continue;
            }
            let shard = self.shards[shard_idx].read();
            let total_in_shard = shard.entries.len();
            let mut consumed = 0usize;
            if offset < total_in_shard {
                for (key, row) in shard.entries.slice_from(offset).iter().take(limit - count) {
                    let entry_bytes = key.len() + row.bytes.len();
                    if entry_bytes > remaining {
                        if count == 0 {
                            return Ok(Err(Error::ByteLimit));
                        }
                        return Ok(encode(shard_idx, offset + consumed).map(|n| (n, count)));
                    }
                    remaining -= entry_bytes;
                    visit(key, &row.bytes)?;
                    count += 1;
                    consumed += 1;
                }
            }
            if offset + consumed < total_in_shard {
                return Ok(encode(shard_idx, offset + consumed).map(|n| (n, count)));
            }
            shard_idx += 1;
            offset = 0;
        }
        let next_cursor = if shard_idx < self.shards.len() {
            shard_idx as u64
        } else {
            0
        };
        Ok(Ok((next_cursor, count)))
    }

    /// A weakly consistent, nonblocking page. Offsets index the current shard
    /// directly. Large keys and values are never cloned for inspection.
    pub fn preview(&self, cursor: u64, limit: usize) -> Option<(Option<u64>, Vec<RowPreview>)> {
        let count = self.shards.len() as u64;
        let mut shard_id = cursor % count;
        let mut offset = usize::try_from(cursor / count).ok()?;
        let limit = limit.clamp(1, 64);
        let mut rows = Vec::with_capacity(limit);
        let stop = shard_id.saturating_add((2 * limit) as u64);
        while shard_id < count {
            if shard_id == stop { return Some((Some(shard_id), rows)); }
            let shard = self.shards[shard_id as usize].0.try_read()?;
            for (key, row) in shard.entries.slice_from(offset).iter() {
                if rows.len() == limit {
                    return Some((Some((offset as u64).checked_mul(count)?.checked_add(shard_id)?), rows));
                }
                rows.push(RowPreview::from_slices(key,&row.bytes));
                offset += 1;
            }
            shard_id += 1;
            offset = 0;
        }
        Some((None, rows))
    }

    /// Add to an existing eight-byte big-endian i64 and return the new value.
    pub fn update_counter(&self, key: &[u8], delta: i64) -> Result<i64, Error> {
        let hash = self.shard_hash.hash_bytes(key);
        let shard_idx = self.shard_hash.shard_from_hash(hash, self.shards.len());
        let mut shard = self.shards[shard_idx].write();
        let Some((_, slot)) = shard.entries.get_mut(hash, key) else {
            return Err(Error::InvalidCounter);
        };
        let next = slot.counter()?.checked_add(delta).ok_or(Error::Overflow)?;
        slot.version = self.next_version(shard_idx)?;
        self.revisions[shard_idx]
            .0
            .store(slot.version, Ordering::Relaxed);
        let encoded = next.to_be_bytes();
        if !slot.bytes.try_overwrite_in_place(&encoded) {
            slot.bytes = SmallBytes::from_slice(&encoded);
        }
        if key.len() <= 8 {
            self.hot_cache[shard_idx].publish(hash, key.len(), pack_hot_key(key), &encoded);
        }
        Ok(next)
    }
}

const MAX_RETAINED_SHARD_CAP: usize = 4096;

struct PooledShards {
    shards: Vec<AlignedSnapshotShard>,
    shard_hash: FastBuildHasher,
    shard_live: Vec<ShardLive>,
    revisions: Vec<Revision>,
    hot_cache: Vec<HotKeyCache>,
}

fn snapshot_shard_pools() -> &'static [Mutex<Vec<PooledShards>>; crate::hw_limits::POOL_BUCKETS] {
    static POOLS: OnceLock<[Mutex<Vec<PooledShards>>; crate::hw_limits::POOL_BUCKETS]> =
        OnceLock::new();
    POOLS.get_or_init(|| std::array::from_fn(|_| Mutex::new(Vec::new())))
}

impl Drop for SnapshotTable {
    fn drop(&mut self) {
        let shard_count = self.shards.len();
        let Some(bucket_idx) = crate::hw_limits::pool_bucket_index(shard_count) else {
            return;
        };
        let max_pooled = crate::hw_limits::max_pooled_for_bucket(shard_count);
        if max_pooled == 0 {
            return;
        }
        let pool_ref = &snapshot_shard_pools()[bucket_idx];
        // Only recycle if pool has room; avoid contending on drop.
        let Ok(pool) = pool_ref.try_lock() else {
            return;
        };
        if pool.len() >= max_pooled {
            return;
        }
        drop(pool);
        for (i, shard) in self.shards.iter_mut().enumerate() {
            let guard = shard.get_mut();
            guard.entries.clear();
            if guard.entries.capacity() > MAX_RETAINED_SHARD_CAP {
                guard.entries.shrink_to_empty(self.shard_hash);
            }
            guard.payload_bytes = 0;
            guard.row_lease = ShardLease::default();
            guard.byte_lease = ShardLease::default();
            *self.shard_live[i].rows.get_mut() = 0;
            *self.shard_live[i].bytes.get_mut() = 0;
            *self.revisions[i].0.get_mut() = 0;
            self.hot_cache[i].reset_mut();
        }
        let pooled = PooledShards {
            shards: std::mem::take(&mut self.shards),
            shard_hash: self.shard_hash,
            shard_live: std::mem::take(&mut self.shard_live),
            revisions: std::mem::take(&mut self.revisions),
            hot_cache: std::mem::take(&mut self.hot_cache),
        };
        if let Ok(mut pool) = pool_ref.try_lock() {
            if pool.len() < max_pooled {
                pool.push(pooled);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Barrier;
    fn b(v: &[u8]) -> Box<[u8]> {
        v.into()
    }
    #[test]
    fn versions_and_quotas_survive_overwrite_delete_and_reinsert() {
        let table = SnapshotTable::new(4, 2, 6);
        assert!(table.put(b(b"a"), b(b"12"), Condition::Absent).unwrap());
        let saved = table.get(b"a").unwrap();
        assert!(table.put(b(b"b"), b(b"ab"), Condition::Any).unwrap());
        assert_eq!(
            table.put(b(b"a"), b(b"123"), Condition::Any),
            Err(Error::ByteLimit)
        );
        assert_eq!(table.put(b(b"c"), b(b""), Condition::Any), Err(Error::Full));
        assert!(!table.put(b(b"a"), b(b"XX"), Condition::Absent).unwrap());
        assert!(table
            .put(b(b"a"), b(b""), Condition::Version(saved.version))
            .unwrap());
        assert_eq!(saved.bytes.as_slice(), b"12");
        assert!(!table.remove(b"a", Some(saved.version)));
        assert!(table.remove(b"a", None));
        assert!(table.put(b(b"a"), b(b"34"), Condition::Absent).unwrap());
        assert!(!table
            .put(b(b"a"), b(b"56"), Condition::Version(saved.version))
            .unwrap());
        assert_eq!(table.used_bytes(), 6);
    }
    #[test]
    fn equal_length_writes_reuse_only_unpinned_snapshot_storage() {
        let table = SnapshotTable::new(3, 2, 64);
        // Inline values (<= 15B) remain isolated on clone without heap allocs.
        let key = b"k".as_slice();
        assert!(table
            .put_bytes(Cow::Borrowed(key), b"1234", Condition::Absent)
            .unwrap());
        assert!(table.get(key).unwrap().bytes.is_inline());
        assert!(table
            .put_bytes(Cow::Owned(key.to_vec()), b"abcd", Condition::Any)
            .unwrap());
        let pinned_inline = table.get(key).unwrap();
        assert_eq!(pinned_inline.bytes.as_slice(), b"abcd");
        assert!(table
            .put_bytes(
                Cow::Borrowed(key),
                b"5678",
                Condition::Version(pinned_inline.version)
            )
            .unwrap());
        assert_eq!(pinned_inline.bytes.as_slice(), b"abcd");
        assert_eq!(table.get(key).unwrap().bytes.as_slice(), b"5678");

        // Heap-backed values (>= 16B) reuse storage only when unpinned.
        let hkey = b"h".as_slice();
        let v1 = b"0123456789abcdef";
        let v2 = b"fedcba9876543210";
        let v3 = b"aaaaaaaaaaaaaaaa";
        assert!(table
            .put_bytes(Cow::Borrowed(hkey), v1, Condition::Absent)
            .unwrap());
        let original = table.get(hkey).unwrap().bytes.as_ptr();
        assert!(table
            .put_bytes(Cow::Borrowed(hkey), v2, Condition::Any)
            .unwrap());
        let pinned = table.get(hkey).unwrap();
        assert_eq!(pinned.bytes.as_ptr(), original);
        assert!(table
            .put_bytes(Cow::Borrowed(hkey), v3, Condition::Version(pinned.version))
            .unwrap());
        let current = table.get(hkey).unwrap();
        assert_ne!(current.bytes.as_ptr(), pinned.bytes.as_ptr());
        assert_eq!(pinned.bytes.as_slice(), v2);
        assert_eq!(current.bytes.as_slice(), v3);
        assert!(current.version > pinned.version);
        assert_eq!(table.used_bytes(), 5 + 17);
    }

    #[test]
    fn contending_writers_preserve_snapshot_and_counter() {
        let table = SnapshotTable::new(8, 16, 200);
        let ready = Barrier::new(8);
        std::thread::scope(|s| {
            for _ in 0..8 {
                s.spawn(|| {
                    ready.wait();
                    table
                        .put(b(b"c"), b(&0i64.to_be_bytes()), Condition::Absent)
                        .unwrap();
                    for _ in 0..1000 {
                        table.update_counter(b"c", 1).unwrap();
                    }
                });
            }
        });
        let row = table.get(b"c").unwrap();
        assert_eq!(row.bytes.as_ref(), &8000i64.to_be_bytes());
        assert_eq!(table.update_counter(b"c", i64::MAX), Err(Error::Overflow));
        assert_eq!(table.get(b"c").unwrap().version, row.version);
    }
    #[test]
    fn independent_shards_share_the_byte_budget() {
        let table = SnapshotTable::new(16, 32, 30);
        let ready = Barrier::new(16);
        std::thread::scope(|s| {
            for i in 0..16 {
                let t = &table;
                let barrier = &ready;
                s.spawn(move || {
                    barrier.wait();
                    let _ = t.put(b(&[i]), b(&[0, 0]), Condition::Any);
                });
            }
        });
        assert_eq!(table.len(), 10);
        assert_eq!(table.used_bytes(), 30);
    }

    #[test]
    fn aud04_dense_key_ring_full_table_scan_visits_every_entry_once_in_linear_time() {
        let t = SnapshotTable::new(16, 20_000, 10 * 1024 * 1024);
        for i in 0..10_000u32 {
            let k = format!("k:{i:05}");
            t.put(
                k.as_bytes().into(),
                b"payload".as_slice().into(),
                Condition::Any,
            )
            .unwrap();
        }
        // Delete 2,000 keys to exercise swap_remove ring_idx updates.
        for i in (0..10_000u32).step_by(5) {
            let k = format!("k:{i:05}");
            assert!(t.remove(k.as_bytes(), None));
        }
        assert_eq!(t.len(), 8_000);

        let mut cursor = 0u64;
        let mut seen = std::collections::HashSet::with_capacity(8_000);
        loop {
            let (next, page) = t.scan(cursor, 64, 1024 * 1024).unwrap();
            for (k, _) in page {
                assert!(seen.insert(k), "duplicate key during dense-ring pagination");
            }
            if next == 0 {
                break;
            }
            cursor = next;
        }
        assert_eq!(seen.len(), 8_000);
    }

    #[test]
    fn hot_key_cache_four_slot_direct_mapped_isolation_and_invalidation() {
        let cache = HotKeyCache::new();
        // Construct 4 distinct hashes mapping to slots 0, 1, 2, 3 via (hash >> 32) & 3.
        let entries: [(u64, &[u8], &[u8]); 4] = [
            (0x11, b"k0", b"value_00"),
            ((1u64 << 32) | 0x22, b"k1", b"value_01"),
            ((2u64 << 32) | 0x33, b"k2", b"value_02"),
            ((3u64 << 32) | 0x44, b"k3", b"value_03"),
        ];
        for &(h, k, v) in &entries {
            cache.publish(h, k.len(), pack_hot_key(k), v);
        }
        // All 4 slots must coexist without evicting one another.
        for &(h, k, v) in &entries {
            let hit = cache.try_get(h, k).expect("expected hot key cache hit");
            assert_eq!(hit.0, v.len());
            assert_eq!(&hit.1.to_le_bytes()[..v.len()], v);
        }
        // Invalidating slot 1 must not disturb slots 0, 2, 3.
        cache.invalidate_if_hash(entries[1].0);
        assert!(cache.try_get(entries[1].0, entries[1].1).is_none());
        assert!(cache.try_get(entries[0].0, entries[0].1).is_some());
        assert!(cache.try_get(entries[2].0, entries[2].1).is_some());
        assert!(cache.try_get(entries[3].0, entries[3].1).is_some());
        // invalidate_all clears every slot.
        cache.invalidate_all();
        for &(h, k, _) in &entries {
            assert!(cache.try_get(h, k).is_none());
        }
    }

    #[test]
    fn snapshot_table_single_flight_reclaim_under_concurrent_writers() {
        use std::sync::Arc;
        // Part 1: Deterministic single-flight verification across 8 concurrent threads.
        let table = Arc::new(SnapshotTable::new(16, 256, 256 * 64));
        let shard0_guard = table.shards[0].write();
        let t_owner = {
            let tbl = Arc::clone(&table);
            std::thread::spawn(move || tbl.reclaim_leases())
        };
        while table.reclaim_runs.load(Ordering::Acquire) == 0 {
            std::thread::yield_now();
        }
        // Thread 1 now holds the single-flight flag while paused on shard 0.
        // 7 concurrent callers must all hit the single-flight fast-exit without blocking.
        let waiters: Vec<_> = (0..7)
            .map(|_| {
                let tbl = Arc::clone(&table);
                std::thread::spawn(move || tbl.reclaim_leases())
            })
            .collect();
        for w in waiters {
            w.join().unwrap();
        }
        assert_eq!(table.reclaim_runs.load(Ordering::Acquire), 1);
        assert_eq!(table.reclaim_skipped.load(Ordering::Acquire), 7);
        drop(shard0_guard);
        t_owner.join().unwrap();
        assert_eq!(table.reclaim_runs.load(Ordering::Acquire), 1);

        // Part 2: Concurrent writers under tight row & byte limits preserve data & counters.
        let mut handles = Vec::new();
        for t in 0..8usize {
            let tbl = Arc::clone(&table);
            handles.push(std::thread::spawn(move || {
                for i in 0..128usize {
                    let key = format!("t{t}_k{i}").into_bytes().into_boxed_slice();
                    let val = vec![(t as u8).wrapping_add(i as u8); 48].into_boxed_slice();
                    let _ = tbl.put(key.clone(), val, Condition::Any);
                    if i % 3 == 0 {
                        let _ = tbl.remove(&key, None);
                    }
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        assert!(table.len() <= 256, "len exceeded max_entries: {}", table.len());
        assert!(table.used_bytes() <= 256 * 64, "used_bytes exceeded max_bytes: {}", table.used_bytes());
        // Clearing must return both counters to exact 0 without underflow.
        table.clear();
        assert_eq!(table.len(), 0);
        assert_eq!(table.used_bytes(), 0);
    }

    #[test]
    fn all_nine_power_of_two_shard_buckets_recycle_cleanly() {
        for shards in [1usize, 2, 4, 8, 16, 32, 64, 128, 256] {
            let t1 = SnapshotTable::new(shards, 1024, 65_536);
            let ptr1 = t1.shards.as_ptr() as usize;
            let _ = t1.put(b"k".to_vec().into_boxed_slice(), b"v".to_vec().into_boxed_slice(), Condition::Any);
            drop(t1);
            let t2 = SnapshotTable::new(shards, 2048, 131_072);
            let ptr2 = t2.shards.as_ptr() as usize;
            assert_eq!(ptr1, ptr2, "expected SnapshotTable {shards}-shard bucket reuse");
            assert_eq!(t2.len(), 0, "recycled SnapshotTable must be empty");

            let b1 = crate::bag::BagTable::new_bag(shards, 1024, 65_536);
            drop(b1);
            let b2 = crate::bag::BagTable::new_bag(shards, 1024, 65_536);
            assert_eq!(b2.len(), 0);

            let c1 = crate::cache::CacheTable::new(shards, 1024, 65_536);
            drop(c1);
            let c2 = crate::cache::CacheTable::new(shards, 1024, 65_536);
            assert_eq!(c2.len(), 0);
        }
    }
}
