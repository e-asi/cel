//! Ordered byte snapshots with lexicographic range partitions.
use super::{
    read, write, AlignedShard, ChunkedQuota, ShardLease, ShardLive, BYTE_LEASE_CHUNK,
    ROW_LEASE_CHUNK,
};
use crate::bplus_tree::{BPlusTree, Entry};
use crate::small_bytes::SmallBytes;
use crate::snapshots::{Condition, Error, KeyedRow, Row};
use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering},
    Arc, RwLock,
};

type Tree = BPlusTree;

#[inline(always)]
fn tree_get<'a>(tree: &'a Tree, key: &[u8]) -> Option<&'a Row> {
    tree.get(key)
}

#[inline(always)]
fn tree_contains_key(tree: &Tree, key: &[u8]) -> bool {
    tree.contains_key(key)
}

#[inline(always)]
fn tree_remove_entry(tree: &mut Tree, key: &[u8]) -> Option<(SmallBytes, Row)> {
    tree.remove_entry(key)
}
// A split is structural, and infrequent. Small tables keep a single tree.
const SPLIT_ROWS: usize = 16384;
const VERSION_LEASE_CHUNK: u64 = 1024;

struct PartitionTree {
    tree: Tree,
    payload_bytes: usize,
    row_lease: ShardLease,
    byte_lease: ShardLease,
    version_next: u64,
    version_limit: u64,
}

impl PartitionTree {
    fn new(tree: Tree, payload_bytes: usize) -> Self {
        Self {
            tree,
            payload_bytes,
            row_lease: ShardLease::default(),
            byte_lease: ShardLease::default(),
            version_next: 0,
            version_limit: 0,
        }
    }
}

struct Partition {
    // Inclusive lower bound. The first partition starts at the empty key.
    lower: SmallBytes,
    state: AlignedShard<PartitionTree>,
    live: ShardLive,
}

impl Partition {
    fn new(lower: SmallBytes, tree: Tree, payload_bytes: usize) -> Self {
        let mut live = ShardLive::new();
        *live.rows.get_mut() = tree.len();
        *live.bytes.get_mut() = payload_bytes;
        Self {
            lower,
            state: AlignedShard(RwLock::new(PartitionTree::new(tree, payload_bytes))),
            live,
        }
    }
}

fn partition(index: &[Arc<Partition>], key: &[u8]) -> usize {
    if index.len() == 1 {
        return 0;
    }
    // Ordered walks, adjacent writes and hot keys often revisit one range.
    // Cache only an index. Check both bounds under the current directory guard
    // so splits, removal, clear and switching tables cannot stale the lookup.
    thread_local! { static LAST: std::cell::Cell<usize> = const { std::cell::Cell::new(0) }; }
    LAST.with(|last| {
        let i = last.get();
        if index.get(i).is_some_and(|p| p.lower.as_slice() <= key)
            && index.get(i + 1).is_none_or(|p| key < p.lower.as_slice())
        {
            return i;
        }
        let i = index.partition_point(|p| p.lower.as_slice() <= key) - 1;
        last.set(i);
        i
    })
}

/// Ordered snapshots with lock-free table-wide quotas and monotonic CAS revisions.
/// Point operations hold the directory read lock and one partition lock.
/// Structural changes take the directory write lock, then adjust accounting.
static NEXT_ORDERED_TABLE_ID: AtomicU64 = AtomicU64::new(1);

const WALK_PREFETCH: usize = 64;
const WALK_MAX_CACHED_ROW_BYTES: usize = 256;

const WALK_CACHE_SLOTS: usize = 4;

struct WalkCache {
    table_id: u64,
    epoch: u64,
    pos: usize,
    entries: Vec<(SmallBytes, Row)>,
}

impl WalkCache {
    const fn new() -> Self {
        Self {
            table_id: 0,
            epoch: 0,
            pos: 0,
            entries: Vec::new(),
        }
    }
}

struct WalkCacheSet {
    slots: [WalkCache; WALK_CACHE_SLOTS],
    next_evict: usize,
}

impl WalkCacheSet {
    const fn new() -> Self {
        Self {
            slots: [const { WalkCache::new() }; WALK_CACHE_SLOTS],
            next_evict: 0,
        }
    }

    #[inline]
    fn find_hit(&mut self, table_id: u64, epoch: u64, key: &[u8]) -> Option<&mut WalkCache> {
        self.slots.iter_mut().find(|slot| {
            slot.table_id == table_id
                && slot.epoch == epoch
                && slot.pos + 1 < slot.entries.len()
                && slot.entries[slot.pos].0.eq_slice(key)
        })
    }

    #[inline]
    fn slot_for(&mut self, table_id: u64) -> &mut WalkCache {
        if let Some(i) = self.slots.iter().position(|s| s.table_id == table_id) {
            return &mut self.slots[i];
        }
        if let Some(i) = self.slots.iter().position(|s| s.table_id == 0) {
            return &mut self.slots[i];
        }
        let i = self.next_evict;
        self.next_evict = (i + 1) % WALK_CACHE_SLOTS;
        &mut self.slots[i]
    }
}

thread_local! {
    static NEXT_WALK_CACHE: std::cell::RefCell<WalkCacheSet> = const { std::cell::RefCell::new(WalkCacheSet::new()) };
    static PREV_WALK_CACHE: std::cell::RefCell<WalkCacheSet> = const { std::cell::RefCell::new(WalkCacheSet::new()) };
}

pub struct OrderedSetTable {
    table_id: u64,
    walk_cache_used: AtomicBool,
    mutation_epoch: AtomicU64,
    root: Arc<Partition>,
    has_split: AtomicBool,
    index: RwLock<Vec<Arc<Partition>>>,
    row_quota: ChunkedQuota,
    byte_quota: ChunkedQuota,
    max_entries: usize,
    max_bytes: usize,
    revision: AtomicU64,
}

impl OrderedSetTable {
    pub fn new(max_entries: usize, max_bytes: usize) -> Self {
        let root = Arc::new(Partition::new(SmallBytes::new(), Tree::new(), 0));
        Self {
            table_id: NEXT_ORDERED_TABLE_ID.fetch_add(1, Ordering::Relaxed),
            walk_cache_used: AtomicBool::new(false),
            mutation_epoch: AtomicU64::new(0),
            index: RwLock::new(vec![Arc::clone(&root)]),
            root,
            has_split: AtomicBool::new(false),
            row_quota: ChunkedQuota::new(max_entries, 16, ROW_LEASE_CHUNK),
            byte_quota: ChunkedQuota::new(max_bytes, 16, BYTE_LEASE_CHUNK),
            max_entries,
            max_bytes,
            revision: AtomicU64::new(0),
        }
    }
    #[inline(always)]
    fn bump_epoch(&self) {
        if self.walk_cache_used.load(Ordering::Acquire)
            && self.walk_cache_used.swap(false, Ordering::SeqCst)
        {
            self.mutation_epoch.fetch_add(1, Ordering::SeqCst);
        }
    }
    pub fn limits(&self) -> (usize, usize) {
        (self.max_entries, self.max_bytes)
    }
    pub fn len(&self) -> usize {
        if !self.has_split.load(Ordering::Acquire) {
            return self.root.live.rows.load(Ordering::Acquire);
        }
        read(&self.index)
            .iter()
            .map(|p| p.live.rows.load(Ordering::Acquire))
            .sum()
    }
    /// The cursor addresses a partition and a position in that partition.
    pub fn preview(&self,cursor:u64,limit:usize)->Option<(Option<u64>,Vec<crate::snapshots::RowPreview>)>{
        let index=self.index.try_read().ok()?;let start=(cursor>>32) as usize;
        let mut offset=cursor as u32 as usize;let limit=limit.clamp(1,64);let mut rows=Vec::with_capacity(limit);
        for (i,partition) in index.iter().enumerate().skip(start){
            // Empty partitions may survive large delete bursts. Bound work even on an empty page.
            if i-start>=limit*2{return Some((Some((i as u64)<<32),rows));}
            let pt=partition.state.0.try_read().ok()?;
            for (key,row) in pt.tree.iter().skip(offset){
                if rows.len()==limit{return Some((Some(((i as u64)<<32)|offset as u64),rows));}
                rows.push(crate::snapshots::RowPreview::from_slices(key,&row.bytes));offset+=1;
            }
            offset=0;
        }
        Some((None,rows))
    }
    pub fn try_usage(&self) -> Option<(usize,usize)> {
        let index = self.index.try_read().ok()?;
        let mut rows = 0usize;
        let mut bytes = 0usize;
        for p in index.iter() {
            rows += p.live.rows.load(Ordering::Acquire);
            bytes += p.live.bytes.load(Ordering::Acquire);
        }
        Some((rows, bytes))
    }
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[inline]
    pub fn contains_key(&self, key: &[u8]) -> bool {
        if !self.has_split.load(Ordering::Acquire) {
            let pt = read(&self.root.state.0);
            return tree_contains_key(&pt.tree, key);
        }
        let idx = read(&self.index);
        let p = &idx[partition(&idx, key)];
        let pt = read(&p.state.0);
        tree_contains_key(&pt.tree, key)
    }
    pub fn used_bytes(&self) -> usize {
        if !self.has_split.load(Ordering::Acquire) {
            return self.root.live.bytes.load(Ordering::Acquire);
        }
        read(&self.index)
            .iter()
            .map(|p| p.live.bytes.load(Ordering::Acquire))
            .sum()
    }
    pub fn reclamation_size(&mut self) -> (usize, usize) {
        let idx = self.index.get_mut().unwrap_or_else(|e| e.into_inner());
        let rows = idx.iter().map(|p| p.live.rows.load(Ordering::Relaxed)).sum();
        let bytes = idx.iter().map(|p| p.live.bytes.load(Ordering::Relaxed)).sum();
        (rows, bytes)
    }

    #[inline(always)]
    fn next_version_leased(&self, version_next: &mut u64, version_limit: &mut u64) -> Result<u64, Error> {
        if *version_next < *version_limit {
            let v = *version_next;
            *version_next = v + 1;
            return Ok(v);
        }
        self.refill_version_lease(version_next, version_limit)
    }

    #[cold]
    fn refill_version_lease(&self, version_next: &mut u64, version_limit: &mut u64) -> Result<u64, Error> {
        let prev = self.revision.fetch_add(VERSION_LEASE_CHUNK, Ordering::Relaxed);
        if prev > u64::MAX - VERSION_LEASE_CHUNK {
            self.revision.store(u64::MAX, Ordering::Relaxed);
            return Err(Error::VersionExhausted);
        }
        let first = prev + 1;
        *version_next = first + 1;
        *version_limit = prev + VERSION_LEASE_CHUNK + 1;
        Ok(first)
    }

    fn reclaim_leases(&self) {
        let idx = read(&self.index);
        for p in idx.iter() {
            let mut pt = write(&p.state.0);
            self.row_quota.flush(&mut pt.row_lease);
            self.byte_quota.flush(&mut pt.byte_lease);
        }
    }

    pub fn get(&self, key: &[u8]) -> Option<Row> {
        if !self.has_split.load(Ordering::Acquire) {
            let pt = read(&self.root.state.0);
            if !self.has_split.load(Ordering::Acquire) {
                return tree_get(&pt.tree, key).cloned();
            }
        }
        let idx = read(&self.index);
        let pt = read(&idx[partition(&idx, key)].state.0);
        tree_get(&pt.tree, key).cloned()
    }

    /// Zero-clone point lookup returning the value byte length directly under the read lock.
    #[inline]
    pub fn get_len(&self, key: &[u8]) -> Option<usize> {
        if !self.has_split.load(Ordering::Acquire) {
            let pt = read(&self.root.state.0);
            if !self.has_split.load(Ordering::Acquire) {
                return tree_get(&pt.tree, key).map(|row| row.bytes.len());
            }
        }
        let idx = read(&self.index);
        let pt = read(&idx[partition(&idx, key)].state.0);
        tree_get(&pt.tree, key).map(|row| row.bytes.len())
    }

    pub fn get_u64(&self, key: &[u8], little: bool) -> Option<(usize, u64)> {
        let decode = |row: &Row| -> (usize, u64) {
            let bytes = row.bytes.as_slice();
            let val = if bytes.len() == 8 {
                let arr: [u8; 8] = bytes.try_into().unwrap();
                if little { u64::from_le_bytes(arr) } else { u64::from_be_bytes(arr) }
            } else {
                0
            };
            (bytes.len(), val)
        };
        if !self.has_split.load(Ordering::Acquire) {
            let pt = read(&self.root.state.0);
            if !self.has_split.load(Ordering::Acquire) {
                return tree_get(&pt.tree, key).map(decode);
            }
        }
        let idx = read(&self.index);
        let pt = read(&idx[partition(&idx, key)].state.0);
        tree_get(&pt.tree, key).map(decode)
    }
    pub fn put(
        &self,
        key: Box<[u8]>,
        bytes: Box<[u8]>,
        condition: Condition,
    ) -> Result<bool, Error> {
        self.put_bytes(std::borrow::Cow::Owned(key.into_vec()), &bytes, condition)
    }

    pub fn put_bytes(
        &self,
        key: std::borrow::Cow<'_, [u8]>,
        bytes: &[u8],
        condition: Condition,
    ) -> Result<bool, Error> {
        if bytes.len() > self.max_bytes {
            return Err(Error::ByteLimit);
        }
        let mut owned_key = Some(key);
        for attempt in 0..3 {
            let greedy = attempt == 0;
            let idx_guard;
            let page: &Partition;
            let mut pt_guard;
            if !self.has_split.load(Ordering::Acquire) {
                let g = write(&self.root.state.0);
                if !self.has_split.load(Ordering::Acquire) {
                    idx_guard = None;
                    page = &self.root;
                    pt_guard = g;
                } else {
                    drop(g);
                    idx_guard = Some(read(&self.index));
                    let idx_ref = idx_guard.as_ref().unwrap();
                    page = &idx_ref[partition(idx_ref, owned_key.as_deref().unwrap())];
                    pt_guard = write(&page.state.0);
                }
            } else {
                idx_guard = Some(read(&self.index));
                let idx_ref = idx_guard.as_ref().unwrap();
                page = &idx_ref[partition(idx_ref, owned_key.as_deref().unwrap())];
                pt_guard = write(&page.state.0);
            }
            self.bump_epoch();
            let PartitionTree {
                tree,
                payload_bytes,
                row_lease,
                byte_lease,
                version_next,
                version_limit,
            } = &mut *pt_guard;
            let key_ref = owned_key.as_deref().unwrap();
            let key_len = key_ref.len();
            match tree.entry(key_ref) {
                Entry::Occupied(mut occ) => {
                    let row = occ.get_mut();
                    match condition {
                        Condition::Absent => return Ok(false),
                        Condition::Version(v) if row.version != v => return Ok(false),
                        _ => {}
                    }
                    let old_len = row.bytes.len();
                    let new_len = bytes.len();
                    if new_len > old_len {
                        let delta = new_len - old_len;
                        if delta > self.max_bytes {
                            return Err(Error::ByteLimit);
                        }
                        let version = self.next_version_leased(version_next, version_limit)?;
                        if self.byte_quota.try_take(byte_lease, delta, greedy).is_err() {
                            drop(pt_guard);
                            drop(idx_guard);
                            if attempt < 2 {
                                self.reclaim_leases();
                                continue;
                            }
                            return Err(Error::ByteLimit);
                        }
                        row.version = version;
                        let retired = Some(std::mem::replace(&mut row.bytes, SmallBytes::from_slice(bytes)));
                        *payload_bytes += delta;
                        page.live.bytes.store(*payload_bytes, Ordering::Release);
                        drop(pt_guard);
                        drop(idx_guard);
                        drop(retired);
                        return Ok(true);
                    } else if old_len == new_len {
                        let version = self.next_version_leased(version_next, version_limit)?;
                        row.version = version;
                        let retired = if row.bytes.try_overwrite_in_place(bytes) {
                            None
                        } else {
                            Some(std::mem::replace(&mut row.bytes, SmallBytes::from_slice(bytes)))
                        };
                        drop(pt_guard);
                        drop(idx_guard);
                        drop(retired);
                        return Ok(true);
                    } else {
                        let version = self.next_version_leased(version_next, version_limit)?;
                        let freed = old_len - new_len;
                        self.byte_quota.release(byte_lease, freed);
                        row.version = version;
                        let retired = Some(std::mem::replace(&mut row.bytes, SmallBytes::from_slice(bytes)));
                        *payload_bytes -= freed;
                        page.live.bytes.store(*payload_bytes, Ordering::Release);
                        drop(pt_guard);
                        drop(idx_guard);
                        drop(retired);
                        return Ok(true);
                    }
                }
                Entry::Vacant(vac) => {
                    if matches!(condition, Condition::Version(_)) {
                        return Ok(false);
                    }
                    let added = bytes
                        .len()
                        .checked_add(key_len)
                        .ok_or(Error::ByteLimit)?;
                    if added > self.max_bytes {
                        return Err(Error::ByteLimit);
                    }
                    let version = self.next_version_leased(version_next, version_limit)?;
                    if self.row_quota.try_take(row_lease, 1, greedy).is_err() {
                        drop(pt_guard);
                        drop(idx_guard);
                        if attempt < 2 {
                            self.reclaim_leases();
                            continue;
                        }
                        return Err(Error::Full);
                    }
                    if self.byte_quota.try_take(byte_lease, added, greedy).is_err() {
                        self.row_quota.release(row_lease, 1);
                        drop(pt_guard);
                        drop(idx_guard);
                        if attempt < 2 {
                            self.reclaim_leases();
                            continue;
                        }
                        return Err(Error::ByteLimit);
                    }
                    let key_sb = SmallBytes::from_cow(owned_key.take().unwrap());
                    let row = Row {
                        version,
                        bytes: SmallBytes::from_slice(bytes),
                    };
                    vac.insert(key_sb, row);
                    *payload_bytes += added;
                    page.live.rows.store(tree.len(), Ordering::Release);
                    page.live.bytes.store(*payload_bytes, Ordering::Release);
                }
            }
            let split = (tree.len() > SPLIT_ROWS).then(|| page.lower.clone());
            drop(pt_guard);
            drop(idx_guard);
            if let Some(lower) = split {
                self.split(&lower);
            }
            return Ok(true);
        }
        unreachable!()
    }
    fn split(&self, lower: &[u8]) {
        let mut idx = write(&self.index);
        let i = partition(&idx, lower);
        let page = Arc::clone(&idx[i]);
        let mut pt = write(&page.state.0);
        if pt.tree.len() <= SPLIT_ROWS {
            return;
        }
        self.bump_epoch();
        if false {
            return;
        }
        let (pivot, right, right_bytes) = pt.tree.split_half();
        pt.payload_bytes -= right_bytes;
        let left_rows = pt.tree.len();
        let left_bytes = pt.payload_bytes;
        page.live.rows.store(left_rows, Ordering::Release);
        page.live.bytes.store(left_bytes, Ordering::Release);
        idx.insert(i + 1, Arc::new(Partition::new(pivot, right, right_bytes)));
        self.has_split.store(true, Ordering::Release);
        drop(pt);
    }

    pub fn remove(&self, key: &[u8], version: Option<u64>) -> bool {
        let idx_guard;
        let i: usize;
        let page: &Partition;
        let mut pt;
        if !self.has_split.load(Ordering::Acquire) {
            let g = write(&self.root.state.0);
            if !self.has_split.load(Ordering::Acquire) {
                idx_guard = None;
                i = 0;
                page = &self.root;
                pt = g;
            } else {
                drop(g);
                idx_guard = Some(read(&self.index));
                let idx_ref = idx_guard.as_ref().unwrap();
                i = partition(idx_ref, key);
                page = &idx_ref[i];
                pt = write(&page.state.0);
            }
        } else {
            idx_guard = Some(read(&self.index));
            let idx_ref = idx_guard.as_ref().unwrap();
            i = partition(idx_ref, key);
            page = &idx_ref[i];
            pt = write(&page.state.0);
        }
        if version.is_some_and(|v| tree_get(&pt.tree, key).is_none_or(|r| r.version != v)) {
            return false;
        }
        let Some(removed) = tree_remove_entry(&mut pt.tree, key) else {
            return false;
        };
        self.bump_epoch();
        let bytes = removed.0.len() + removed.1.bytes.len();
        pt.payload_bytes -= bytes;
        let live_rows = pt.tree.len();
        let live_bytes = pt.payload_bytes;
        self.row_quota.release(&mut pt.row_lease, 1);
        self.byte_quota.release(&mut pt.byte_lease, bytes);
        page.live.rows.store(live_rows, Ordering::Release);
        page.live.bytes.store(live_bytes, Ordering::Release);
        let prune = i != 0 && pt.tree.is_empty();
        drop(pt);
        drop(idx_guard);
        drop(removed);
        if prune {
            let mut idx = write(&self.index);
            let i = partition(&idx, key);
            if i != 0 && read(&idx[i].state.0).tree.is_empty() {
                let dead = idx.remove(i);
                let mut pt = write(&dead.state.0);
                self.row_quota.flush(&mut pt.row_lease);
                self.byte_quota.flush(&mut pt.byte_lease);
                let cap = idx.capacity();
                if cap > 1024 && idx.len() <= cap / 4 {
                    idx.shrink_to_fit();
                }
            }
        }
        true
    }
    pub fn update_counter(&self, key: &[u8], delta: i64) -> Result<i64, Error> {
        let idx = read(&self.index);
        let mut pt = write(&idx[partition(&idx, key)].state.0);
        self.bump_epoch();
        let PartitionTree { tree, version_next, version_limit, .. } = &mut *pt;
        let row = tree.get_mut(key).ok_or(Error::InvalidCounter)?;
        let next = row.counter()?.checked_add(delta).ok_or(Error::Overflow)?;
        row.version = self.next_version_leased(version_next, version_limit)?;
        let encoded = next.to_be_bytes();
        if !row.bytes.try_overwrite_in_place(&encoded) {
            row.bytes = SmallBytes::from_slice(&encoded);
        }
        Ok(next)
    }
    pub fn clear(&self) -> usize {
        self.clear_detached().0
    }
    pub fn clear_detached(&self) -> (usize, Vec<Box<dyn std::any::Any + Send>>) {
        let mut idx = write(&self.index);
        let mut root_pt = write(&self.root.state.0);
        self.bump_epoch();
        let old_root_tree = std::mem::take(&mut root_pt.tree);
        let mut rows = old_root_tree.len();
        root_pt.payload_bytes = 0;
        root_pt.row_lease = ShardLease::default();
        root_pt.byte_lease = ShardLease::default();
        self.root.live.rows.store(0, Ordering::Release);
        self.root.live.bytes.store(0, Ordering::Release);
        drop(root_pt);
        let mut detached_extra: Vec<Arc<Partition>> = Vec::new();
        if idx.len() > 1 {
            detached_extra = idx.split_off(1);
            for p in &detached_extra {
                rows += read(&p.state.0).tree.len();
            }
        }
        self.has_split.store(false, Ordering::Release);
        self.row_quota.reset();
        self.byte_quota.reset();
        if rows == 0 {
            return (0, Vec::new());
        }
        (rows, vec![Box::new((old_root_tree, detached_extra))])
    }

    pub fn first(&self) -> Option<KeyedRow> {
        self.neighbor(None, false)
    }
    #[inline]
    fn decode_u64_len(bytes: &[u8], little: bool) -> (usize, u64) {
        let val = if bytes.len() == 8 {
            let arr: [u8; 8] = bytes.try_into().unwrap();
            if little { u64::from_le_bytes(arr) } else { u64::from_be_bytes(arr) }
        } else {
            0
        };
        (bytes.len(), val)
    }

    pub fn first_small(&self) -> Option<(SmallBytes, SmallBytes)> {
        self.neighbor_small(None, false)
    }

    pub fn first_small_u64(&self, little: bool) -> Option<(SmallBytes, usize, u64)> {
        self.neighbor_small(None, false).map(|(k, v)| {
            let (len, val) = Self::decode_u64_len(v.as_slice(), little);
            (k, len, val)
        })
    }

    pub fn next_small_u64(&self, key: &[u8], little: bool) -> Option<(SmallBytes, usize, u64)> {
        let epoch = self.mutation_epoch.load(Ordering::Acquire);
        let hit = NEXT_WALK_CACHE.with(|cell| {
            let mut set = cell.borrow_mut();
            if let Some(cache) = set.find_hit(self.table_id, epoch, key) {
                cache.pos += 1;
                let (ref k, ref v) = cache.entries[cache.pos];
                let (len, val) = Self::decode_u64_len(v.bytes.as_slice(), little);
                Some((k.clone(), len, val))
            } else {
                None
            }
        });
        if hit.is_some() {
            return hit;
        }
        self.next_refill_small(key).map(|(k, v)| {
            let (len, val) = Self::decode_u64_len(v.as_slice(), little);
            (k, len, val)
        })
    }
    pub fn next_small(&self, key: &[u8]) -> Option<(SmallBytes, SmallBytes)> {
        let epoch = self.mutation_epoch.load(Ordering::Acquire);
        let hit = NEXT_WALK_CACHE.with(|cell| {
            let mut set = cell.borrow_mut();
            if let Some(cache) = set.find_hit(self.table_id, epoch, key) {
                cache.pos += 1;
                let (ref k, ref v) = cache.entries[cache.pos];
                Some((k.clone(), v.bytes.clone()))
            } else {
                None
            }
        });
        if hit.is_some() {
            return hit;
        }
        self.next_refill_small(key)
    }

    fn next_refill_small(&self, key: &[u8]) -> Option<(SmallBytes, SmallBytes)> {
        if !self.walk_cache_used.load(Ordering::Relaxed) {
            self.walk_cache_used.store(true, Ordering::SeqCst);
        }
        let fill_from_tree = |tree: &Tree, epoch: u64| -> Option<(SmallBytes, SmallBytes)> {
            let mut iter = tree.range_after(key);
            let first = iter.next()?;
            let result = (first.0.clone(), first.1.bytes.clone());
            if first.0.len() + first.1.bytes.len() <= WALK_MAX_CACHED_ROW_BYTES {
                NEXT_WALK_CACHE.with(|cell| {
                    let mut set = cell.borrow_mut();
                    let cache = set.slot_for(self.table_id);
                    cache.table_id = self.table_id;
                    cache.epoch = epoch;
                    cache.pos = 0;
                    cache.entries.clear();
                    cache.entries.push((first.0.clone(), first.1.clone()));
                    for (k, v) in iter.take(WALK_PREFETCH - 1) {
                        if k.len() + v.bytes.len() > WALK_MAX_CACHED_ROW_BYTES {
                            break;
                        }
                        cache.entries.push((k.clone(), v.clone()));
                    }
                });
            }
            Some(result)
        };
        if !self.has_split.load(Ordering::Acquire) {
            let pt = read(&self.root.state.0);
            if !self.has_split.load(Ordering::Acquire) {
                let epoch = self.mutation_epoch.load(Ordering::Acquire);
                return fill_from_tree(&pt.tree, epoch);
            }
        }
        {
            let idx = read(&self.index);
            let i = partition(&idx, key);
            let pt = read(&idx[i].state.0);
            let epoch = self.mutation_epoch.load(Ordering::Acquire);
            let found = fill_from_tree(&pt.tree, epoch);
            if found.is_some() || i + 1 == idx.len() {
                return found;
            }
        }
        self.neighbor_small(Some(key), false)
    }

    pub fn last_small(&self) -> Option<(SmallBytes, SmallBytes)> {
        self.neighbor_small(None, true)
    }

    pub fn last_small_u64(&self, little: bool) -> Option<(SmallBytes, usize, u64)> {
        self.neighbor_small(None, true).map(|(k, v)| {
            let (len, val) = Self::decode_u64_len(v.as_slice(), little);
            (k, len, val)
        })
    }

    pub fn prev_small_u64(&self, key: &[u8], little: bool) -> Option<(SmallBytes, usize, u64)> {
        let epoch = self.mutation_epoch.load(Ordering::Acquire);
        let hit = PREV_WALK_CACHE.with(|cell| {
            let mut set = cell.borrow_mut();
            if let Some(cache) = set.find_hit(self.table_id, epoch, key) {
                cache.pos += 1;
                let (ref k, ref v) = cache.entries[cache.pos];
                let (len, val) = Self::decode_u64_len(v.bytes.as_slice(), little);
                Some((k.clone(), len, val))
            } else {
                None
            }
        });
        if hit.is_some() {
            return hit;
        }
        self.prev_refill_small(key).map(|(k, v)| {
            let (len, val) = Self::decode_u64_len(v.as_slice(), little);
            (k, len, val)
        })
    }

    pub fn prev_small(&self, key: &[u8]) -> Option<(SmallBytes, SmallBytes)> {
        let epoch = self.mutation_epoch.load(Ordering::Acquire);
        let hit = PREV_WALK_CACHE.with(|cell| {
            let mut set = cell.borrow_mut();
            if let Some(cache) = set.find_hit(self.table_id, epoch, key) {
                cache.pos += 1;
                let (ref k, ref v) = cache.entries[cache.pos];
                Some((k.clone(), v.bytes.clone()))
            } else {
                None
            }
        });
        if hit.is_some() {
            return hit;
        }
        self.prev_refill_small(key)
    }

    fn prev_refill_small(&self, key: &[u8]) -> Option<(SmallBytes, SmallBytes)> {
        if !self.walk_cache_used.load(Ordering::Relaxed) {
            self.walk_cache_used.store(true, Ordering::SeqCst);
        }
        let fill_from_tree = |tree: &Tree, epoch: u64| -> Option<(SmallBytes, SmallBytes)> {
            let mut iter = tree.range_before_rev(key);
            let first = iter.next()?;
            let result = (first.0.clone(), first.1.bytes.clone());
            if first.0.len() + first.1.bytes.len() <= WALK_MAX_CACHED_ROW_BYTES {
                PREV_WALK_CACHE.with(|cell| {
                    let mut set = cell.borrow_mut();
                    let cache = set.slot_for(self.table_id);
                    cache.table_id = self.table_id;
                    cache.epoch = epoch;
                    cache.pos = 0;
                    cache.entries.clear();
                    cache.entries.push((first.0.clone(), first.1.clone()));
                    for (k, v) in iter.take(WALK_PREFETCH - 1) {
                        if k.len() + v.bytes.len() > WALK_MAX_CACHED_ROW_BYTES {
                            break;
                        }
                        cache.entries.push((k.clone(), v.clone()));
                    }
                });
            }
            Some(result)
        };
        if !self.has_split.load(Ordering::Acquire) {
            let pt = read(&self.root.state.0);
            if !self.has_split.load(Ordering::Acquire) {
                let epoch = self.mutation_epoch.load(Ordering::Acquire);
                return fill_from_tree(&pt.tree, epoch);
            }
        }
        {
            let idx = read(&self.index);
            let i = partition(&idx, key);
            let pt = read(&idx[i].state.0);
            let epoch = self.mutation_epoch.load(Ordering::Acquire);
            let found = fill_from_tree(&pt.tree, epoch);
            if found.is_some() || i == 0 {
                return found;
            }
        }
        self.neighbor_small(Some(key), true)
    }
    fn neighbor_small(&self, key: Option<&[u8]>, reverse: bool) -> Option<(SmallBytes, SmallBytes)> {
        fn candidate(tree: &Tree, key: Option<&[u8]>, reverse: bool) -> Option<(SmallBytes, SmallBytes)> {
            let pair = match (key, reverse) {
                (Some(k), false) => tree.range_after(k).next(),
                (Some(k), true) => tree.range_before_rev(k).next(),
                (None, false) => tree.first_key_value(),
                (None, true) => tree.last_key_value(),
            };
            pair.map(|(k, v)| (k.clone(), v.bytes.clone()))
        }
        if !self.has_split.load(Ordering::Acquire) {
            let pt = read(&self.root.state.0);
            if !self.has_split.load(Ordering::Acquire) {
                return candidate(&pt.tree, key, reverse);
            }
        }
        let start = |idx: &[Arc<Partition>]| {
            key.map_or(if reverse { idx.len() - 1 } else { 0 }, |k| {
                partition(idx, k)
            })
        };
        {
            let idx = read(&self.index);
            let i = start(&idx);
            let found = candidate(&read(&idx[i].state.0).tree, key, reverse);
            if found.is_some() || (reverse && i == 0) || (!reverse && i + 1 == idx.len()) {
                return found;
            }
        }
        let idx = write(&self.index);
        let mut i = start(&idx);
        let mut bound = key;
        loop {
            let pt = read(&idx[i].state.0);
            if let Some(row) = candidate(&pt.tree, bound, reverse) {
                return Some(row);
            }
            if reverse {
                i = i.checked_sub(1)?;
            } else {
                i += 1;
                if i == idx.len() {
                    return None;
                }
            }
            bound = None;
        }
    }
    pub fn last(&self) -> Option<KeyedRow> {
        self.neighbor(None, true)
    }
    pub fn next(&self, key: &[u8]) -> Option<KeyedRow> {
        let epoch = self.mutation_epoch.load(Ordering::Acquire);
        let hit = NEXT_WALK_CACHE.with(|cell| {
            let mut set = cell.borrow_mut();
            if let Some(cache) = set.find_hit(self.table_id, epoch, key) {
                cache.pos += 1;
                let (ref k, ref v) = cache.entries[cache.pos];
                Some((k.to_boxed(), v.clone()))
            } else {
                None
            }
        });
        if hit.is_some() {
            return hit;
        }
        self.next_refill(key)
    }

    fn next_refill(&self, key: &[u8]) -> Option<KeyedRow> {
        if !self.walk_cache_used.load(Ordering::Relaxed) {
            self.walk_cache_used.store(true, Ordering::SeqCst);
        }
        let fill_from_tree = |tree: &Tree, epoch: u64| -> Option<KeyedRow> {
            let mut iter = tree.range_after(key);
            let first = iter.next()?;
            let result = (first.0.to_boxed(), first.1.clone());
            if first.0.len() + first.1.bytes.len() <= WALK_MAX_CACHED_ROW_BYTES {
                NEXT_WALK_CACHE.with(|cell| {
                    let mut set = cell.borrow_mut();
                    let cache = set.slot_for(self.table_id);
                    cache.table_id = self.table_id;
                    cache.epoch = epoch;
                    cache.pos = 0;
                    cache.entries.clear();
                    cache.entries.push((first.0.clone(), first.1.clone()));
                    for (k, v) in iter.take(WALK_PREFETCH - 1) {
                        if k.len() + v.bytes.len() > WALK_MAX_CACHED_ROW_BYTES {
                            break;
                        }
                        cache.entries.push((k.clone(), v.clone()));
                    }
                });
            }
            Some(result)
        };
        if !self.has_split.load(Ordering::Acquire) {
            let pt = read(&self.root.state.0);
            if !self.has_split.load(Ordering::Acquire) {
                let epoch = self.mutation_epoch.load(Ordering::Acquire);
                return fill_from_tree(&pt.tree, epoch);
            }
        }
        {
            let idx = read(&self.index);
            let i = partition(&idx, key);
            let pt = read(&idx[i].state.0);
            let epoch = self.mutation_epoch.load(Ordering::Acquire);
            let found = fill_from_tree(&pt.tree, epoch);
            if found.is_some() || i + 1 == idx.len() {
                return found;
            }
        }
        self.neighbor(Some(key), false)
    }
    pub fn prev(&self, key: &[u8]) -> Option<KeyedRow> {
        let epoch = self.mutation_epoch.load(Ordering::Acquire);
        let hit = PREV_WALK_CACHE.with(|cell| {
            let mut set = cell.borrow_mut();
            if let Some(cache) = set.find_hit(self.table_id, epoch, key) {
                cache.pos += 1;
                let (ref k, ref v) = cache.entries[cache.pos];
                Some((k.to_boxed(), v.clone()))
            } else {
                None
            }
        });
        if hit.is_some() {
            return hit;
        }
        self.prev_refill(key)
    }

    fn prev_refill(&self, key: &[u8]) -> Option<KeyedRow> {
        if !self.walk_cache_used.load(Ordering::Relaxed) {
            self.walk_cache_used.store(true, Ordering::SeqCst);
        }
        let fill_from_tree = |tree: &Tree, epoch: u64| -> Option<KeyedRow> {
            let mut iter = tree.range_before_rev(key);
            let first = iter.next()?;
            let result = (first.0.to_boxed(), first.1.clone());
            if first.0.len() + first.1.bytes.len() <= WALK_MAX_CACHED_ROW_BYTES {
                PREV_WALK_CACHE.with(|cell| {
                    let mut set = cell.borrow_mut();
                    let cache = set.slot_for(self.table_id);
                    cache.table_id = self.table_id;
                    cache.epoch = epoch;
                    cache.pos = 0;
                    cache.entries.clear();
                    cache.entries.push((first.0.clone(), first.1.clone()));
                    for (k, v) in iter.take(WALK_PREFETCH - 1) {
                        if k.len() + v.bytes.len() > WALK_MAX_CACHED_ROW_BYTES {
                            break;
                        }
                        cache.entries.push((k.clone(), v.clone()));
                    }
                });
            }
            Some(result)
        };
        if !self.has_split.load(Ordering::Acquire) {
            let pt = read(&self.root.state.0);
            if !self.has_split.load(Ordering::Acquire) {
                let epoch = self.mutation_epoch.load(Ordering::Acquire);
                return fill_from_tree(&pt.tree, epoch);
            }
        }
        {
            let idx = read(&self.index);
            let i = partition(&idx, key);
            let pt = read(&idx[i].state.0);
            let epoch = self.mutation_epoch.load(Ordering::Acquire);
            let found = fill_from_tree(&pt.tree, epoch);
            if found.is_some() || i == 0 {
                return found;
            }
        }
        self.neighbor(Some(key), true)
    }

    fn neighbor(&self, key: Option<&[u8]>, reverse: bool) -> Option<KeyedRow> {
        fn candidate(tree: &Tree, key: Option<&[u8]>, reverse: bool) -> Option<KeyedRow> {
            let pair = match (key, reverse) {
                (Some(k), false) => tree.range_after(k).next(),
                (Some(k), true) => tree.range_before_rev(k).next(),
                (None, false) => tree.first_key_value(),
                (None, true) => tree.last_key_value(),
            };
            pair.map(|(k, v)| (k.to_boxed(), v.clone()))
        }
        if !self.has_split.load(Ordering::Acquire) {
            let pt = read(&self.root.state.0);
            if !self.has_split.load(Ordering::Acquire) {
                return candidate(&pt.tree, key, reverse);
            }
        }
        let start = |idx: &[Arc<Partition>]| {
            key.map_or(if reverse { idx.len() - 1 } else { 0 }, |k| {
                partition(idx, k)
            })
        };
        {
            let idx = read(&self.index);
            let i = start(&idx);
            let found = candidate(&read(&idx[i].state.0).tree, key, reverse);
            if found.is_some() || (reverse && i == 0) || (!reverse && i + 1 == idx.len()) {
                return found;
            }
        }
        // Recheck both sides of a boundary under one directory guard. Never take
        // a second partition lock in reverse order while an ascending scan holds one.
        let idx = write(&self.index);
        let mut i = start(&idx);
        let mut bound = key;
        loop {
            let pt = read(&idx[i].state.0);
            if let Some(row) = candidate(&pt.tree, bound, reverse) {
                return Some(row);
            }
            if reverse {
                i = i.checked_sub(1)?;
            } else {
                i += 1;
                if i == idx.len() {
                    return None;
                }
            }
            bound = None;
        }
    }

    /// Collect rows in the inclusive interval as inline `SmallBytes` pairs.
    pub fn range_small(
        &self,
        start: &[u8],
        end: &[u8],
        limit: usize,
        mut remaining: usize,
    ) -> Result<Vec<(SmallBytes, SmallBytes)>, Error> {
        let mut out = Vec::with_capacity(limit.min(256));
        if limit == 0 || start > end {
            return Ok(out);
        }
        if !self.has_split.load(Ordering::Acquire) {
            let pt = read(&self.root.state.0);
            if !self.has_split.load(Ordering::Acquire) {
                for (k, v) in pt.tree.range_inclusive(start, end) {
                    remaining = remaining
                        .checked_sub(k.len() + v.bytes.len())
                        .ok_or(Error::ByteLimit)?;
                    out.push((k.clone(), v.bytes.clone()));
                    if out.len() == limit {
                        return Ok(out);
                    }
                }
                return Ok(out);
            }
        }
        let idx = read(&self.index);
        let begin = partition(&idx, start);
        let last = partition(&idx, end);
        let mut held = Vec::new();
        for p in &idx[begin..=last] {
            let pt = read(&p.state.0);
            for (k, v) in pt.tree.range_inclusive(start, end) {
                remaining = remaining
                    .checked_sub(k.len() + v.bytes.len())
                    .ok_or(Error::ByteLimit)?;
                out.push((k.clone(), v.bytes.clone()));
                if out.len() == limit {
                    return Ok(out);
                }
            }
            held.push(pt);
        }
        Ok(out)
    }
        /// Collect rows in the inclusive interval within both reply limits.
    pub fn range(
        &self,
        start: &[u8],
        end: &[u8],
        limit: usize,
        max_bytes: usize,
    ) -> Result<Vec<KeyedRow>, Error> {
        if start > end {
            return Ok(Vec::new());
        }
        self.scan(start, Some(end), None, limit, max_bytes)
    }

    pub fn range_for_each<E>(
        &self,
        start: &[u8],
        end: &[u8],
        limit: usize,
        mut remaining: usize,
        mut f: impl FnMut(&SmallBytes, &SmallBytes) -> Result<(), E>,
    ) -> Result<usize, Result<Error, E>> {
        if start > end || limit == 0 {
            return Ok(0);
        }
        let mut count = 0usize;

        if !self.has_split.load(Ordering::Acquire) {
            let pt = read(&self.root.state.0);
            if !self.has_split.load(Ordering::Acquire) {
                let iter = pt.tree.range_inclusive(start, end);
                for (k, v) in iter {
                    remaining = remaining
                        .checked_sub(k.len() + v.bytes.len())
                        .ok_or(Ok(Error::ByteLimit))?;
                    f(k, &v.bytes).map_err(Err)?;
                    count += 1;
                    if count == limit {
                        break;
                    }
                }
                return Ok(count);
            }
        }
        let idx = read(&self.index);
        let begin = partition(&idx, start);
        let last = partition(&idx, end);
        let mut held = Vec::new();
        for p in &idx[begin..=last] {
            let pt = read(&p.state.0);
            let iter = pt.tree.range_inclusive(start, end);
            for (k, v) in iter {
                remaining = remaining
                    .checked_sub(k.len() + v.bytes.len())
                    .ok_or(Ok(Error::ByteLimit))?;
                f(k, &v.bytes).map_err(Err)?;
                count += 1;
                if count == limit {
                    return Ok(count);
                }
            }
            held.push(pt);
        }
        Ok(count)
    }

    pub fn prefix_for_each<E>(
        &self,
        prefix: &[u8],
        limit: usize,
        mut remaining: usize,
        mut f: impl FnMut(&SmallBytes, &SmallBytes) -> Result<(), E>,
    ) -> Result<usize, Result<Error, E>> {
        if limit == 0 {
            return Ok(0);
        }
        let mut count = 0usize;

        if !self.has_split.load(Ordering::Acquire) {
            let pt = read(&self.root.state.0);
            if !self.has_split.load(Ordering::Acquire) {
                let iter = pt.tree.range_from(prefix);
                for (k, v) in iter {
                    if !k.starts_with(prefix) {
                        break;
                    }
                    remaining = remaining
                        .checked_sub(k.len() + v.bytes.len())
                        .ok_or(Ok(Error::ByteLimit))?;
                    f(k, &v.bytes).map_err(Err)?;
                    count += 1;
                    if count == limit {
                        break;
                    }
                }
                return Ok(count);
            }
        }
        let idx = read(&self.index);
        let begin = partition(&idx, prefix);
        let mut held = Vec::new();
        for p in &idx[begin..] {
            let pt = read(&p.state.0);
            let iter = pt.tree.range_from(prefix);
            for (k, v) in iter {
                if !k.starts_with(prefix) {
                    return Ok(count);
                }
                remaining = remaining
                    .checked_sub(k.len() + v.bytes.len())
                    .ok_or(Ok(Error::ByteLimit))?;
                f(k, &v.bytes).map_err(Err)?;
                count += 1;
                if count == limit {
                    return Ok(count);
                }
            }
            held.push(pt);
        }
        Ok(count)
    }
    /// Collect consecutive rows whose keys start with the supplied prefix.
    pub fn prefix(
        &self,
        prefix: &[u8],
        limit: usize,
        max_bytes: usize,
    ) -> Result<Vec<KeyedRow>, Error> {
        self.scan(prefix, None, Some(prefix), limit, max_bytes)
    }
    fn scan(
        &self,
        start: &[u8],
        end: Option<&[u8]>,
        prefix: Option<&[u8]>,
        limit: usize,
        mut remaining: usize,
    ) -> Result<Vec<KeyedRow>, Error> {
        let mut out = Vec::new();
        if limit == 0 {
            return Ok(out);
        }
        let idx = read(&self.index);
        let begin = partition(&idx, start);
        let last = end.map_or(idx.len() - 1, |key| partition(&idx, key));
        let mut held = Vec::new();
        for p in &idx[begin..=last] {
            let pt = read(&p.state.0);
            for (k, v) in pt.tree.range_from(start) {
                if end.is_some_and(|e| k.as_slice() > e) {
                    break;
                }
                if prefix.is_some_and(|pre| !k.starts_with(pre)) {
                    return Ok(out);
                }
                remaining = remaining
                    .checked_sub(k.len() + v.bytes.len())
                    .ok_or(Error::ByteLimit)?;
                out.push((k.to_boxed(), v.clone()));
                if out.len() == limit {
                    return Ok(out);
                }
            }
            held.push(pt);
        }
        Ok(out)
    }

    /// Remove an inclusive interval atomically and drop the detached rows off-lock.
    pub fn remove_range(&self, start: &[u8], end: &[u8]) -> usize {
        if start > end {
            return 0;
        }
        let mut idx = write(&self.index);
        self.bump_epoch();
        let begin = partition(&idx, start);
        let last = partition(&idx, end);
        let mut removed = Vec::new();
        for p in &idx[begin..=last] {
            let mut pt = write(&p.state.0);
            let (p_entries, p_bytes) = pt.tree.remove_range(start, end);
            let p_removed = p_entries.len();
            removed.extend(p_entries);
            if p_removed != 0 {
                pt.payload_bytes -= p_bytes;
                self.row_quota.release(&mut pt.row_lease, p_removed);
                self.byte_quota.release(&mut pt.byte_lease, p_bytes);
                p.live.rows.store(pt.tree.len(), Ordering::Release);
                p.live.bytes.store(pt.payload_bytes, Ordering::Release);
            }
        }
        let n = removed.len();
        if n != 0 {
            for dead in idx.extract_if(begin.max(1)..last + 1, |p| {
                read(&p.state.0).tree.is_empty()
            }) {
                let mut pt = write(&dead.state.0);
                self.row_quota.flush(&mut pt.row_lease);
                self.byte_quota.flush(&mut pt.byte_lease);
            }
            let cap = idx.capacity();
            if cap > 1024 && idx.len() <= cap / 4 {
                idx.shrink_to_fit();
            }
        }
        drop(idx);
        drop(removed);
        n
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn b(s: &[u8]) -> Box<[u8]> {
        s.into()
    }

    #[test]
    fn ordered_partitions_preserve_snapshots_cas_and_range_boundaries() {
        let count = SPLIT_ROWS * 4 + 3;
        let table = OrderedSetTable::new(count, count * 16);
        let key = |i: usize| (i as u64).to_be_bytes();
        std::thread::scope(|scope| {
            for worker in 0..8 {
                let table = &table;
                scope.spawn(move || {
                    for i in (worker..count).step_by(8) {
                        table
                            .put_bytes(std::borrow::Cow::Borrowed(&key(i)), &key(i), Condition::Absent)
                            .unwrap();
                    }
                });
            }
        });
        assert_eq!((table.len(), table.used_bytes()), (count, count * 16));
        let pivot = read(&table.index)[1].lower.to_boxed();
        let middle = u64::from_be_bytes((&*pivot).try_into().unwrap()) as usize;
        assert_eq!(table.prev(&pivot).unwrap().0.as_ref(), &key(middle - 1));
        assert_eq!(table.next(&key(middle - 1)).unwrap().0, pivot);
        let pinned = table.get(&pivot).unwrap();
        let from = key(middle - 1);
        let to = key(middle + 1);
        assert_eq!(
            table.range(&from, &to, 3, 47).unwrap_err(),
            Error::ByteLimit
        );
        let window = table.range(&from, &to, 3, 48).unwrap();
        assert_eq!(
            window.iter().map(|(k, _)| k.as_ref()).collect::<Vec<_>>(),
            [&from[..], &pivot[..], &to[..]]
        );
        assert_eq!(table.prefix(&[], count, count * 16).unwrap().len(), count);
        assert_eq!(table.remove_range(&from, &to), 3);
        assert_eq!(table.clear(), count - 3);
        table
            .put(pivot.clone(), Box::new([1; 8]), Condition::Absent)
            .unwrap();
        assert!(!table
            .put(pivot, Box::new([2; 8]), Condition::Version(pinned.version))
            .unwrap());
        assert_eq!(&*pinned.bytes, &key(middle));
    }

    #[test]
    fn concurrent_ordered_growth_never_overbooks_bytes() {
        let n = SPLIT_ROWS * 2;
        let table = OrderedSetTable::new(n + 1, n * 16 + 4);
        for i in 0..n {
            let key = (i as u64).to_be_bytes();
            table
                .put(Box::new(key), Box::new(key), Condition::Absent)
                .unwrap();
        }
        let barrier = std::sync::Barrier::new(8);
        std::thread::scope(|s| {
            let mut writers = Vec::new();
            for i in 0..8 {
                let (t, gate) = (&table, &barrier);
                writers.push(s.spawn(move || {
                    gate.wait();
                    t.put(
                        Box::new(((i * n / 8) as u64).to_be_bytes()),
                        Box::new([0; 12]),
                        Condition::Any,
                    )
                }));
            }
            let results: Vec<_> = writers.into_iter().map(|w| w.join().unwrap()).collect();
            assert_eq!(results.iter().filter(|r| **r == Ok(true)).count(), 1);
            assert_eq!(
                results
                    .iter()
                    .filter(|r| **r == Err(Error::ByteLimit))
                    .count(),
                7
            );
        });
        assert_eq!((table.len(), table.used_bytes()), (n, n * 16 + 4));
    }

    #[test]
    fn ordered_navigation_range_prefix_and_remove_range() {
        let t = OrderedSetTable::new(16, 1024);
        for (k, v) in [
            (&b"user:02"[..], &b"bob"[..]),
            (&b"user:01"[..], &b"alice"[..]),
            (&b"user:03"[..], &b"carol"[..]),
            (&b"item:01"[..], &b"sword"[..]),
        ] {
            assert!(t.put(b(k), b(v), Condition::Absent).unwrap());
        }
        assert_eq!(t.len(), 4);
        assert_eq!(t.first().unwrap().0.as_ref(), b"item:01");
        assert_eq!(t.last().unwrap().0.as_ref(), b"user:03");
        assert_eq!(t.next(b"item:01").unwrap().0.as_ref(), b"user:01");
        assert_eq!(t.prev(b"user:02").unwrap().0.as_ref(), b"user:01");
        assert!(t.prev(b"item:01").is_none());
        assert!(t.next(b"user:03").is_none());

        let users = t.prefix(b"user:", 10, 4096).unwrap();
        let keys: Vec<&[u8]> = users.iter().map(|(k, _)| k.as_ref()).collect();
        assert_eq!(
            keys,
            vec![&b"user:01"[..], &b"user:02"[..], &b"user:03"[..]]
        );

        let slice = t.range(b"user:01", b"user:02", 10, 4096).unwrap();
        assert_eq!(slice.len(), 2);

        assert_eq!(t.remove_range(b"user:01", b"user:02"), 2);
        assert_eq!(t.len(), 2);
        assert_eq!(t.clear(), 2);
        assert_eq!(t.len(), 0);
        assert_eq!(t.used_bytes(), 0);
    }

    #[test]
    fn ordered_set_cas_and_counters() {
        let t = OrderedSetTable::new(4, 256);
        assert!(t.put(b(b"k"), b(b"v1"), Condition::Absent).unwrap());
        let r1 = t.get(b"k").unwrap();
        assert!(!t
            .put(b(b"k"), b(b"v2"), Condition::Version(r1.version + 1))
            .unwrap());
        assert!(t
            .put(b(b"k"), b(b"v2"), Condition::Version(r1.version))
            .unwrap());
        assert_eq!(&*r1.bytes, b"v1");

        assert!(t
            .put(b(b"c"), Box::new(10i64.to_be_bytes()), Condition::Absent)
            .unwrap());
        assert_eq!(t.update_counter(b"c", 5).unwrap(), 15);
        assert_eq!(t.get(b"c").unwrap().counter().unwrap(), 15);
    }

    #[test]
    fn prev_walk_cache_and_range_for_each_match_across_mutations_and_splits() {
        let t = OrderedSetTable::new(100_000, 64 * 1024 * 1024);
        let n: u64 = 20_000; // exceeds SPLIT_ROWS (16384)
        for i in 1..=n {
            t.put(Box::from(i.to_be_bytes()), Box::from(i.to_be_bytes()), Condition::Any).unwrap();
        }
        // Full reverse walk via last_small_u64 + prev_small_u64
        let mut cur = t.last_small_u64(false);
        let mut count = 0u64;
        let mut sum = 0u64;
        let mut expected = n;
        while let Some((k, len, v)) = cur {
            assert_eq!(len, 8);
            assert_eq!(v, expected);
            sum += v;
            count += 1;
            expected -= 1;
            cur = t.prev_small_u64(k.as_slice(), false);
        }
        assert_eq!(count, n);
        assert_eq!(sum, n * (n + 1) / 2);

        // Mutate middle key and ensure PREV_WALK_CACHE invalidates cleanly
        let mid = 10_000u64;
        t.put(Box::from(mid.to_be_bytes()), Box::from((mid + 7).to_be_bytes()), Condition::Any).unwrap();
        let (_, _, v_after) = t.prev_small_u64(&(mid + 1).to_be_bytes(), false).unwrap();
        assert_eq!(v_after, mid + 7);

        // range_for_each across partition boundary
        let mut streamed = Vec::new();
        let got = t
            .range_for_each::<()>(
                &16_300u64.to_be_bytes(),
                &16_500u64.to_be_bytes(),
                256,
                1024 * 1024,
                |k, v| {
                    streamed.push((
                        u64::from_be_bytes(k.as_slice().try_into().unwrap()),
                        u64::from_be_bytes(v.as_slice().try_into().unwrap()),
                    ));
                    Ok(())
                },
            )
            .unwrap();
        assert_eq!(got, 201);
        assert_eq!(streamed.first(), Some(&(16_300, 16_300)));
        assert_eq!(streamed.last(), Some(&(16_500, 16_500)));

        // prefix_for_each across partition boundary (0x4000 = 16384 ..= 0x40ff = 16639)
        let pref = [0u8, 0, 0, 0, 0, 0, 0x40];
        let expected_prefix = t.prefix(&pref, 512, 1024 * 1024).unwrap();
        let mut streamed_prefix = Vec::new();
        let got_pref = t
            .prefix_for_each::<()>(&pref, 512, 1024 * 1024, |k, v| {
                streamed_prefix.push((k.as_slice().to_vec(), v.as_slice().to_vec()));
                Ok(())
            })
            .unwrap();
        assert_eq!(got_pref, expected_prefix.len());
        assert_eq!(got_pref, 256);
        let expected_pairs: Vec<(Vec<u8>, Vec<u8>)> = expected_prefix
            .into_iter()
            .map(|(k, r)| (k.to_vec(), r.bytes.as_slice().to_vec()))
            .collect();
        assert_eq!(streamed_prefix, expected_pairs);
    }

    #[test]
    fn ordered_set_multi_slot_walk_cache_interleaved_tables_and_writes() {
        let tables: Vec<OrderedSetTable> = (0..4)
            .map(|_| OrderedSetTable::new(1024, 1024 * 1024))
            .collect();
        for (ti, tbl) in tables.iter().enumerate() {
            for i in 0..40u64 {
                let k = (i * 2 + ti as u64 * 1000).to_be_bytes();
                let v = (i + 1).to_be_bytes();
                tbl.put_bytes(std::borrow::Cow::Borrowed(&k), &v, Condition::Absent).unwrap();
            }
        }
        // Interleave next() walks across all 4 tables (exercising 4-slot WalkCacheSet),
        // and mutate table 1 mid-walk to verify generation invalidation.
        let mut cursors: Vec<Option<Vec<u8>>> = vec![None; 4];
        let mut counts = [0usize; 4];
        for step in 0..45 {
            if step == 10 {
                // Insert a new key in table 1 between step 10 and 11.
                let k = (1000 + 21u64).to_be_bytes();
                tables[1].put_bytes(std::borrow::Cow::Borrowed(&k), &999u64.to_be_bytes(), Condition::Absent).unwrap();
            }
            for ti in 0..4 {
                let next_k = match &cursors[ti] {
                    None => tables[ti].first().map(|(k, _)| k.to_vec()),
                    Some(cur) => tables[ti].next(cur).map(|(k, _)| k.to_vec()),
                };
                if let Some(k) = next_k {
                    if let Some(prev) = &cursors[ti] {
                        assert!(k > *prev, "table {ti} walked out of order");
                    }
                    cursors[ti] = Some(k);
                    counts[ti] += 1;
                }
            }
        }
        assert_eq!(counts[0], 40);
        assert_eq!(counts[1], 41, "mid-walk insert must be observed after cache invalidation");
        assert_eq!(counts[2], 40);
        assert_eq!(counts[3], 40);
    }
}
