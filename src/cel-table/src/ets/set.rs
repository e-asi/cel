//! `EtsSet`: unbounded, sharded, intrusive hash table storing complete `RowEntry` objects.
//!
//! - Uses `StripedRwLock` (cache-line-padded reader stripes) for high-concurrency reads.
//! - Stores `RowEntry` directly inside `hashbrown::HashTable<RowEntry>` (key lives inside the row,
//!   zero duplication, zero reassembly on `lookup`, zero quota leasing on writes).
//! - Supports `safe_fixtable`: while `fix_count > 0`, deletions mark `entry.version = 0`
//!   (in-place tombstone, zero extra memory) and suppress rehash/shrink so `first`/`next`
//!   iterators remain stable; tombstones are swept when `fix_count` drops to 0.

use crate::ets::filter::{project_cols, RowFilter};
use crate::ets::row::{
    hash_u64, CellValue, ColSlot, CounterOp, KeyKind, KeyRef, RowEntry, RowPayload, RowSchema,
    StoredRow,
};
use crate::ets::{EtsError, EtsInfo, EtsTableKind};
use crate::fast_hash::FastBuildHasher;
use crate::StripedRwLock;
use hashbrown::HashTable;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;

const DEFAULT_SHARDS: usize = 64;

#[repr(align(64))]
struct AlignedSetShard(StripedRwLock<SetShard>);

struct SetShard {
    table: HashTable<RowEntry>,
    live: usize,
    approx_bytes: u64,
    has_tombstones: bool,
    next_version: AtomicU64,
    /// Monotonic mutation counter used to validate/invalidate `select_page` shard snapshots.
    mutation_epoch: AtomicU64,
}

impl SetShard {
    fn new() -> Self {
        Self {
            table: HashTable::new(),
            live: 0,
            approx_bytes: 0,
            has_tombstones: false,
            next_version: AtomicU64::new(1),
            mutation_epoch: AtomicU64::new(1),
        }
    }

    #[inline(always)]
    fn bump_epoch_mut(&mut self) {
        let e = self.mutation_epoch.get_mut();
        *e = e.wrapping_add(1);
    }

    #[inline(always)]
    fn bump_epoch_atomic(&self) {
        self.mutation_epoch.fetch_add(1, Ordering::Release);
    }

    #[inline(always)]
    fn adjust_bytes(&mut self, old_bytes: u64, new_bytes: u64) {
        if new_bytes >= old_bytes {
            self.approx_bytes = self.approx_bytes.saturating_add(new_bytes - old_bytes);
        } else {
            self.approx_bytes = self.approx_bytes.saturating_sub(old_bytes - new_bytes);
        }
    }

    #[inline(always)]
    fn alloc_version_mut(&mut self) -> u64 {
        let slot = self.next_version.get_mut();
        loop {
            let e = *slot;
            *slot = e.wrapping_add(1);
            if e != 0 {
                return (e << 32) | 2;
            }
        }
    }

    fn sweep_tombstones(&mut self) {
        if !self.has_tombstones {
            return;
        }
        self.table.retain(|e| !e.is_tombstone());
        self.has_tombstones = false;
        self.bump_epoch_mut();
    }
}

/// Cursor returned by `first` / `next` for `EtsSet` traversal.
/// Encodes `(shard_idx, entry_index_in_shard)` or carries the full row directly.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SetCursor {
    pub shard: usize,
    pub index: usize,
}

struct CachedShardPage {
    shard_idx: usize,
    epoch: u64,
    /// 1-to-1 with `shard.table.iter().enumerate()`; `None` marks a tombstone.
    entries: Vec<Option<RowPayload>>,
}

pub struct EtsSet {
    schema: Arc<RowSchema>,
    shards: Box<[AlignedSetShard]>,
    shard_mask: usize,
    hasher: FastBuildHasher,
    seed: u64,
    fix_count: AtomicU32,
    /// Lazily populated single-shard snapshot cache for O(1) cursor positioning in `select_page`.
    /// Never touched by `lookup` / `insert` / `delete` / `update_element` hot paths.
    page_cache: std::sync::Mutex<Vec<CachedShardPage>>,
}

impl EtsSet {
    pub fn new(schema: Arc<RowSchema>) -> Self {
        Self::with_shards(schema, DEFAULT_SHARDS)
    }

    pub fn with_shards(schema: Arc<RowSchema>, shards: usize) -> Self {
        let count = shards.max(1).next_power_of_two();
        let hasher = FastBuildHasher::new();
        let seed = {
            use std::hash::{BuildHasher, Hasher};
            let mut h = hasher.build_hasher();
            h.write_u64(0x9e37_79b9_7f4a_7c15);
            h.finish()
        };
        let shard_vec: Vec<_> = (0..count)
            .map(|_| AlignedSetShard(StripedRwLock::new(SetShard::new())))
            .collect();
        Self {
            schema,
            shards: shard_vec.into_boxed_slice(),
            shard_mask: count - 1,
            hasher,
            seed,
            fix_count: AtomicU32::new(0),
            page_cache: std::sync::Mutex::new(Vec::new()),
        }
    }

    #[inline(always)]
    pub fn schema(&self) -> &RowSchema {
        &self.schema
    }

    #[inline(always)]
    fn shard_idx(&self, hash: u64) -> usize {
        // Use high bits for shard selection so hashbrown's low-bit control tag stays uncorrelated.
        ((hash >> 32) as usize) & self.shard_mask
    }

    #[inline(always)]
    fn hash_row(&self, row: &RowPayload) -> u64 {
        row.hash_key(&self.schema, &self.hasher, self.seed)
    }

    #[inline(always)]
    fn hash_key_ref(&self, key: KeyRef<'_>) -> Result<u64, EtsError> {
        key.hash(&self.schema, &self.hasher, self.seed)
    }

    /// Specialized single-column u64 lookup (zero `KeyRef` enum dispatch, register-only).
    #[inline]
    pub fn lookup_u64(&self, key: u64) -> Option<RowPayload> {
        let KeyKind::SingleU64 { slot } = self.schema.key_kind else {
            return self.lookup(KeyRef::U64(key)).ok().flatten();
        };
        let h = hash_u64(key, self.seed);
        let shard = self.shards[self.shard_idx(h)].0.read();
        let slot = slot as usize;
        shard
            .table
            .find(h, |e| e.hash == h && !e.is_tombstone() && e.row.fixed_at(slot) == key)
            .map(|e| e.row.to_payload())
    }

    /// Specialized single-column u64 scalar element lookup (zero row clone).
    #[inline]
    pub fn lookup_element_u64_fixed(&self, key: u64, fixed_slot: usize) -> Option<u64> {
        let KeyKind::SingleU64 { slot } = self.schema.key_kind else {
            return None;
        };
        let h = hash_u64(key, self.seed);
        let shard = self.shards[self.shard_idx(h)].0.read();
        let key_slot = slot as usize;
        shard
            .table
            .find(h, |e| e.hash == h && !e.is_tombstone() && e.row.fixed_at(key_slot) == key)
            .map(|e| e.row.fixed_at(fixed_slot))
    }

    /// Direct-JIT single-u64-key scalar column lookup.
    /// Returns `None` if schema is not `SingleU64` or `col` is not a fixed scalar column.
    #[inline]
    pub fn lookup_element_u64_col(&self, key: u64, col: usize) -> Option<Option<u64>> {
        let KeyKind::SingleU64 { slot: key_slot } = self.schema.key_kind else {
            return None;
        };
        let desc = self.schema.cols.get(col)?;
        let ColSlot::Fixed { slot: val_slot, .. } = desc.slot else {
            return None;
        };
        let h = hash_u64(key, self.seed);
        let shard = self.shards[self.shard_idx(h)].0.read();
        let ks = key_slot as usize;
        let vs = val_slot as usize;
        Some(
            shard
                .table
                .find(h, |e| e.hash == h && !e.is_tombstone() && e.row.fixed_at(ks) == key)
                .map(|e| e.row.fixed_at(vs)),
        )
    }

    /// Direct-JIT single-u64-key membership check.
    #[inline]
    pub fn member_u64_fast(&self, key: u64) -> Option<bool> {
        let KeyKind::SingleU64 { slot: key_slot } = self.schema.key_kind else {
            return None;
        };
        let h = hash_u64(key, self.seed);
        let shard = self.shards[self.shard_idx(h)].0.read();
        let ks = key_slot as usize;
        Some(
            shard
                .table
                .find(h, |e| e.hash == h && !e.is_tombstone() && e.row.fixed_at(ks) == key)
                .is_some(),
        )
    }

    /// Shared schema check for 4-column fixed `u64`/`i64` rows (`insert_u64_4`).
    #[inline]
    pub fn is_u64_4_schema(&self) -> bool {
        self.schema.var_count == 0
            && self.schema.fixed_count == 4
            && self.schema.cols.iter().all(|c| {
                matches!(
                    c.slot,
                    ColSlot::Fixed {
                        kind: crate::ets::ScalarKind::U64 | crate::ets::ScalarKind::I64,
                        ..
                    }
                )
            })
    }

    /// Shared schema check for a single `u64`/`i64` fixed scalar column (`update_element_u64`).
    #[inline]
    pub fn is_u64_scalar_col(&self, col: usize) -> bool {
        matches!(
            self.schema.cols.get(col).map(|c| c.slot),
            Some(ColSlot::Fixed {
                kind: crate::ets::ScalarKind::U64 | crate::ets::ScalarKind::I64,
                ..
            })
        )
    }

    /// Direct-JIT single-u64-key scalar column update under shared read lock + per-row seqlock.
    #[inline]
    pub fn update_element_u64_col(&self, key: u64, col: usize, val: u64) -> Option<bool> {
        let KeyKind::SingleU64 { slot: key_slot } = self.schema.key_kind else {
            return None;
        };
        if self.schema.is_key_col(col) || !self.is_u64_scalar_col(col) {
            return None;
        }
        let ColSlot::Fixed { slot: val_slot, .. } = self.schema.cols.get(col)?.slot else {
            return None;
        };
        let h = hash_u64(key, self.seed);
        let shard = self.shards[self.shard_idx(h)].0.read();
        let ks = key_slot as usize;
        let Some(existing) = shard
            .table
            .find(h, |e| e.hash == h && !e.is_tombstone() && e.row.fixed_at(ks) == key)
        else {
            return Some(false);
        };
        let prev = existing.lock_seqlock();
        existing.row.fixed_atomic(val_slot as usize).store(val, Ordering::Release);
        existing.commit_seqlock(prev, &shard.next_version);
        shard.bump_epoch_atomic();
        Some(true)
    }

    /// Direct-JIT single-u64-key lock-free counter increment under shared read lock.
    /// Returns `None` on schema mismatch, missing key, or overflow (caller falls back for exact error).
    #[inline]
    pub fn update_counter_u64_col(&self, key: u64, col: usize, delta: i64) -> Option<i64> {
        let KeyKind::SingleU64 { slot: key_slot } = self.schema.key_kind else {
            return None;
        };
        if self.schema.is_key_col(col) {
            return None;
        }
        let desc = self.schema.cols.get(col)?;
        let (val_slot, kind) = match desc.slot {
            ColSlot::Fixed { slot, kind: kind @ (crate::ets::ScalarKind::I64 | crate::ets::ScalarKind::U64) } => {
                (slot as usize, kind)
            }
            _ => return None,
        };
        let h = hash_u64(key, self.seed);
        let shard = self.shards[self.shard_idx(h)].0.read();
        let ks = key_slot as usize;
        let existing = shard
            .table
            .find(h, |e| e.hash == h && !e.is_tombstone() && e.row.fixed_at(ks) == key)?;
        existing
            .try_seqlock_write(&shard.next_version, || {
                let cell = existing.row.fixed_atomic(val_slot);
                let cur = cell.load(Ordering::Acquire);
                let next_i64 = match kind {
                    crate::ets::ScalarKind::I64 => (cur as i64).checked_add(delta).ok_or(())?,
                    crate::ets::ScalarKind::U64 => {
                        let next_u64 = if delta >= 0 {
                            cur.checked_add(delta as u64).ok_or(())?
                        } else {
                            cur.checked_sub(delta.unsigned_abs()).ok_or(())?
                        };
                        i64::try_from(next_u64).map_err(|_| ())?
                    }
                    _ => return Err(()),
                };
                cell.store(next_i64 as u64, Ordering::Release);
                shard.bump_epoch_atomic();
                Ok(next_i64)
            })
            .ok()
    }

    /// Direct-JIT 4-column fixed u64 row insert (zero `RowPayload` dispatch).
    #[inline]
    pub fn insert_u64_4_fast(&self, cols: [u64; 4]) -> Option<bool> {
        let KeyKind::SingleU64 { slot: key_slot } = self.schema.key_kind else {
            return None;
        };
        if !self.is_u64_4_schema() {
            return None;
        }
        let ks = key_slot as usize;
        let key = cols[ks];
        let h = hash_u64(key, self.seed);
        let row = RowPayload::from_inline_fixed(cols);
        const INLINE_FIXED_BYTES: u64 = std::mem::size_of::<RowEntry>() as u64;
        let mut shard_guard = self.shards[self.shard_idx(h)].0.write();
        shard_guard.bump_epoch_mut();
        let shard = &mut *shard_guard;
        if let Some(existing) =
            shard.table.find_mut(h, |e| e.hash == h && e.row.fixed_at(ks) == key)
        {
            let was_tombstone = existing.is_tombstone();
            let old_bytes = if was_tombstone { 0 } else { INLINE_FIXED_BYTES };
            existing.row = StoredRow::from_payload(row);
            existing.bump_version_in_epoch(&shard.next_version);
            if was_tombstone {
                shard.live += 1;
            }
            shard.adjust_bytes(old_bytes, INLINE_FIXED_BYTES);
            return Some(true);
        }
        let version = shard.alloc_version_mut();
        shard.table.insert_unique(h, RowEntry::new(h, version, row), |e| e.hash);
        shard.live += 1;
        shard.approx_bytes = shard.approx_bytes.saturating_add(INLINE_FIXED_BYTES);
        Some(true)
    }

    /// Insert or replace a complete row (`ets:insert/2`).
    pub fn insert(&self, row: RowPayload) -> bool {
        let h = self.hash_row(&row);
        let new_bytes = row.approx_bytes() as u64;
        let mut shard_guard = self.shards[self.shard_idx(h)].0.write();
        shard_guard.bump_epoch_mut();
        let shard = &mut *shard_guard;
        let schema = &self.schema;
        if let Some(existing) =
            shard.table.find_mut(h, |e| e.hash == h && e.row.key_eq_row(schema, &row))
        {
            let was_tombstone = existing.is_tombstone();
            let old_bytes = if was_tombstone { 0 } else { existing.row.approx_bytes() as u64 };
            existing.row = StoredRow::from_payload(row);
            existing.bump_version_in_epoch(&shard.next_version);
            if was_tombstone {
                shard.live += 1;
            }
            shard.adjust_bytes(old_bytes, new_bytes);
            return true;
        }
        let version = shard.alloc_version_mut();
        let entry = RowEntry::new(h, version, row);
        shard.table.insert_unique(h, entry, |e| e.hash);
        shard.live += 1;
        shard.approx_bytes = shard.approx_bytes.saturating_add(new_bytes);
        true
    }

    /// Insert a complete row only if its key is not currently present (`ets:insert_new/2`).
    pub fn insert_new(&self, row: RowPayload) -> bool {
        let h = self.hash_row(&row);
        let new_bytes = row.approx_bytes() as u64;
        let mut shard_guard = self.shards[self.shard_idx(h)].0.write();
        shard_guard.bump_epoch_mut();
        let shard = &mut *shard_guard;
        let schema = &self.schema;
        if let Some(existing) =
            shard.table.find_mut(h, |e| e.hash == h && e.row.key_eq_row(schema, &row))
        {
            if !existing.is_tombstone() {
                return false;
            }
            existing.row = StoredRow::from_payload(row);
            existing.bump_version_in_epoch(&shard.next_version);
            shard.live += 1;
            shard.approx_bytes = shard.approx_bytes.saturating_add(new_bytes);
            return true;
        }
        let version = shard.alloc_version_mut();
        shard.table.insert_unique(h, RowEntry::new(h, version, row), |e| e.hash);
        shard.live += 1;
        shard.approx_bytes = shard.approx_bytes.saturating_add(new_bytes);
        true
    }

    /// Batch insert (`ets:insert/2` with a list of rows).
    pub fn insert_many(&self, rows: Vec<RowPayload>) -> usize {
        let count = rows.len();
        for row in rows {
            self.insert(row);
        }
        count
    }

    /// Point lookup returning the complete row (`ets:lookup/2`).
    #[inline]
    pub fn lookup(&self, key: KeyRef<'_>) -> Result<Option<RowPayload>, EtsError> {
        let h = self.hash_key_ref(key)?;
        let shard = self.shards[self.shard_idx(h)].0.read();
        let schema = &self.schema;
        Ok(shard
            .table
            .find(h, |e| e.hash == h && !e.is_tombstone() && e.row.key_eq_ref(schema, key))
            .map(|e| e.row.to_payload()))
    }

    /// Point lookup returning `(version, row)` for optimistic CAS.
    #[inline]
    /// Typed versioned lookup returning `VersionedRow { version, row }`.
    pub fn lookup_versioned_row(
        &self,
        key: KeyRef<'_>,
    ) -> Result<Option<super::VersionedRow>, EtsError> {
        Ok(self
            .lookup_versioned(key)?
            .map(|(version, row)| super::VersionedRow { version, row }))
    }

    pub fn lookup_versioned(&self, key: KeyRef<'_>) -> Result<Option<(u64, RowPayload)>, EtsError> {
        let h = self.hash_key_ref(key)?;
        let shard = self.shards[self.shard_idx(h)].0.read();
        let schema = &self.schema;
        Ok(shard
            .table
            .find(h, |e| e.hash == h && !e.is_tombstone() && e.row.key_eq_ref(schema, key))
            .map(|e| e.snapshot_versioned()))
    }

    /// Optimistic compare-and-exchange by row version.
    pub fn compare_exchange(&self, expected_version: u64, row: RowPayload) -> bool {
        if expected_version == 0 {
            return false;
        }
        let h = self.hash_row(&row);
        let new_bytes = row.approx_bytes() as u64;
        let mut shard_guard = self.shards[self.shard_idx(h)].0.write();
        shard_guard.bump_epoch_mut();
        let shard = &mut *shard_guard;
        let schema = &self.schema;
        let Some(existing) =
            shard.table.find_mut(h, |e| e.hash == h && !e.is_tombstone() && e.row.key_eq_row(schema, &row))
        else {
            return false;
        };
        if existing.version() != expected_version {
            return false;
        }
        let old_bytes = existing.row.approx_bytes() as u64;
        existing.row = StoredRow::from_payload(row);
        existing.bump_version_in_epoch(&shard.next_version);
        shard.adjust_bytes(old_bytes, new_bytes);
        true
    }

    /// Zero-copy existence check (`ets:member/2`).
    #[inline]
    pub fn member(&self, key: KeyRef<'_>) -> Result<bool, EtsError> {
        let h = self.hash_key_ref(key)?;
        let shard = self.shards[self.shard_idx(h)].0.read();
        let schema = &self.schema;
        Ok(shard
            .table
            .find(h, |e| e.hash == h && !e.is_tombstone() && e.row.key_eq_ref(schema, key))
            .is_some())
    }

    /// Single-column read without cloning unrelated columns (`ets:lookup_element/3`).
    #[inline]
    pub fn lookup_element(&self, key: KeyRef<'_>, col: usize) -> Result<Option<CellValue>, EtsError> {
        let _ = self.schema.col_desc(col)?;
        let h = self.hash_key_ref(key)?;
        let shard = self.shards[self.shard_idx(h)].0.read();
        let schema = &self.schema;
        match shard
            .table
            .find(h, |e| e.hash == h && !e.is_tombstone() && e.row.key_eq_ref(schema, key))
        {
            Some(e) => Ok(Some(e.row.get_col(schema, col)?)),
            None => Ok(None),
        }
    }

    /// In-place single-column update (`ets:update_element/3`).
    ///
    /// For fixed-width scalar columns, executes lock-free under a shared shard read lock
    /// via `AtomicU64::store` so concurrent readers and same-key/same-shard updates never stall.
    #[inline]
    pub fn update_element(
        &self,
        key: KeyRef<'_>,
        col: usize,
        val: CellValue,
    ) -> Result<bool, EtsError> {
        if self.schema.is_key_col(col) {
            return Err(EtsError::ImmutableKeyColumn(col));
        }
        let desc = self.schema.col_desc(col)?;
        let h = self.hash_key_ref(key)?;
        if let (ColSlot::Fixed { slot, .. }, CellValue::Scalar(v)) = (desc.slot, &val) {
            let shard = self.shards[self.shard_idx(h)].0.read();
            let schema = &self.schema;
            let Some(existing) = shard
                .table
                .find(h, |e| e.hash == h && !e.is_tombstone() && e.row.key_eq_ref(schema, key))
            else {
                return Ok(false);
            };
            let prev = existing.lock_seqlock();
            existing.row.fixed_atomic(slot as usize).store(*v, Ordering::Release);
            existing.commit_seqlock(prev, &shard.next_version);
        shard.bump_epoch_atomic();
            return Ok(true);
        }
        let mut shard_guard = self.shards[self.shard_idx(h)].0.write();
        shard_guard.bump_epoch_mut();
        let shard = &mut *shard_guard;
        let schema = &self.schema;
        let Some(existing) = shard
            .table
            .find_mut(h, |e| e.hash == h && !e.is_tombstone() && e.row.key_eq_ref(schema, key))
        else {
            return Ok(false);
        };
        let old_bytes = existing.row.approx_bytes() as u64;
        existing.row.set_col(schema, col, val)?;
        let new_bytes = existing.row.approx_bytes() as u64;
        existing.bump_version_in_epoch(&shard.next_version);
        shard.adjust_bytes(old_bytes, new_bytes);
        Ok(true)
    }

    /// Atomic multi-column in-place update (`ets:update_element/3` with list of `{Pos, Val}`).
    pub fn update_elements(
        &self,
        key: KeyRef<'_>,
        updates: &[(usize, CellValue)],
    ) -> Result<bool, EtsError> {
        for (col, val) in updates {
            if self.schema.is_key_col(*col) {
                return Err(EtsError::ImmutableKeyColumn(*col));
            }
            let desc = self.schema.col_desc(*col)?;
            match (desc.slot, val) {
                (ColSlot::Fixed { .. }, CellValue::Scalar(_))
                | (ColSlot::Var { .. }, CellValue::Bytes(_)) => {}
                _ => return Err(EtsError::TypeMismatch { col: *col }),
            }
        }
        let h = self.hash_key_ref(key)?;
        let mut shard_guard = self.shards[self.shard_idx(h)].0.write();
        shard_guard.bump_epoch_mut();
        let shard = &mut *shard_guard;
        let schema = &self.schema;
        let Some(existing) = shard
            .table
            .find_mut(h, |e| e.hash == h && !e.is_tombstone() && e.row.key_eq_ref(schema, key))
        else {
            return Ok(false);
        };
        let old_bytes = existing.row.approx_bytes() as u64;
        let mut staged = existing.row.to_payload();
        for (col, val) in updates {
            staged.set_col(schema, *col, val.clone())?;
        }
        let new_bytes = staged.approx_bytes() as u64;
        existing.row = StoredRow::from_payload(staged);
        existing.bump_version_in_epoch(&shard.next_version);
        shard.adjust_bytes(old_bytes, new_bytes);
        Ok(true)
    }

    /// Atomic in-place counter update (`ets:update_counter/3`).
    ///
    /// Executes lock-free under a shared `StripedRwLock` read guard using `AtomicU64` CAS,
    /// eliminating write-lock contention on hot keys and never blocking concurrent readers.
    #[inline]
    pub fn update_counter(&self, key: KeyRef<'_>, op: CounterOp) -> Result<i64, EtsError> {
        let h = self.hash_key_ref(key)?;
        let shard = self.shards[self.shard_idx(h)].0.read();
        let schema = &self.schema;
        let Some(existing) = shard
            .table
            .find(h, |e| e.hash == h && !e.is_tombstone() && e.row.key_eq_ref(schema, key))
        else {
            return Err(EtsError::KeyNotFound);
        };
        let res = existing.try_seqlock_write(&shard.next_version, || {
            existing.row.apply_counter_atomic(schema, op)
        });
        if res.is_ok() {
            shard.bump_epoch_atomic();
        }
        res
    }

    /// Atomic multi-column counter update with optional `default_row` inserted when key is absent
    /// (`ets:update_counter/4`).
    pub fn update_counters_default(
        &self,
        key: KeyRef<'_>,
        ops: &[CounterOp],
        default_row: Option<RowPayload>,
    ) -> Result<Vec<i64>, EtsError> {
        let h = self.hash_key_ref(key)?;
        if ops.len() == 1 {
            let shard = self.shards[self.shard_idx(h)].0.read();
            let schema = &self.schema;
            if let Some(existing) = shard
                .table
                .find(h, |e| e.hash == h && !e.is_tombstone() && e.row.key_eq_ref(schema, key))
            {
                let next = existing.try_seqlock_write(&shard.next_version, || {
                    existing.row.apply_counter_atomic(schema, ops[0])
                })?;
                shard.bump_epoch_atomic();
                return Ok(vec![next]);
            }
        }
        let mut shard_guard = self.shards[self.shard_idx(h)].0.write();
        shard_guard.bump_epoch_mut();
        let shard = &mut *shard_guard;
        let schema = &self.schema;

        if let Some(existing) = shard
            .table
            .find_mut(h, |e| e.hash == h && !e.is_tombstone() && e.row.key_eq_ref(schema, key))
        {
            let mut staged = existing.row.to_payload();
            let mut results = Vec::with_capacity(ops.len());
            for &op in ops {
                results.push(staged.apply_counter(schema, op)?);
            }
            existing.row = StoredRow::from_payload(staged);
            existing.bump_version_in_epoch(&shard.next_version);
            return Ok(results);
        }

        let Some(mut row) = default_row else {
            return Err(EtsError::KeyNotFound);
        };
        if !row.key_eq_ref(schema, key) {
            return Err(EtsError::KeyKindMismatch);
        }
        let mut results = Vec::with_capacity(ops.len());
        for &op in ops {
            results.push(row.apply_counter(schema, op)?);
        }
        let new_bytes = row.approx_bytes() as u64;
        let version = shard.alloc_version_mut();
        if let Some(tomb) =
            shard.table.find_mut(h, |e| e.hash == h && e.row.key_eq_row(schema, &row))
        {
            tomb.row = StoredRow::from_payload(row);
            tomb.set_version(version);
        } else {
            shard.table.insert_unique(h, RowEntry::new(h, version, row), |e| e.hash);
        }
        shard.live += 1;
        shard.approx_bytes = shard.approx_bytes.saturating_add(new_bytes);
        Ok(results)
    }

    /// Atomic lookup-and-delete (`ets:take/2`).
    pub fn take(&self, key: KeyRef<'_>) -> Result<Option<RowPayload>, EtsError> {
        let h = self.hash_key_ref(key)?;
        let fixed = self.fix_count.load(Ordering::Acquire) > 0;
        let mut shard_guard = self.shards[self.shard_idx(h)].0.write();
        shard_guard.bump_epoch_mut();
        let shard = &mut *shard_guard;
        let schema = &self.schema;
        if fixed {
            let Some(existing) = shard
                .table
                .find_mut(h, |e| e.hash == h && !e.is_tombstone() && e.row.key_eq_ref(schema, key))
            else {
                return Ok(None);
            };
            let old_bytes = existing.row.approx_bytes() as u64;
            let row = existing.row.to_payload();
            existing.set_version(0);
            shard.live -= 1;
            shard.approx_bytes = shard.approx_bytes.saturating_sub(old_bytes);
            shard.has_tombstones = true;
            return Ok(Some(row));
        }
        let Ok(entry) = shard
            .table
            .find_entry(h, |e| e.hash == h && !e.is_tombstone() && e.row.key_eq_ref(schema, key))
        else {
            return Ok(None);
        };
        let (removed, _) = entry.remove();
        shard.live -= 1;
        let old_bytes = removed.row.approx_bytes() as u64;
        shard.approx_bytes = shard.approx_bytes.saturating_sub(old_bytes);
        Ok(Some(removed.row.to_payload()))
    }

    /// Direct-JIT single-u64-key delete without cloning the removed row payload.
    #[inline]
    pub fn delete_u64_fast(&self, key: u64) -> Option<bool> {
        let KeyKind::SingleU64 { slot: key_slot } = self.schema.key_kind else {
            return None;
        };
        let ks = key_slot as usize;
        let h = hash_u64(key, self.seed);
        let fixed = self.fix_count.load(Ordering::Acquire) > 0;
        let mut shard_guard = self.shards[self.shard_idx(h)].0.write();
        shard_guard.bump_epoch_mut();
        let shard = &mut *shard_guard;
        if fixed {
            let Some(existing) = shard
                .table
                .find_mut(h, |e| e.hash == h && !e.is_tombstone() && e.row.fixed_at(ks) == key)
            else {
                return Some(false);
            };
            let old_bytes = existing.row.approx_bytes() as u64;
            existing.set_version(0);
            shard.live -= 1;
            shard.approx_bytes = shard.approx_bytes.saturating_sub(old_bytes);
            shard.has_tombstones = true;
            return Some(true);
        }
        let Ok(entry) = shard
            .table
            .find_entry(h, |e| e.hash == h && !e.is_tombstone() && e.row.fixed_at(ks) == key)
        else {
            return Some(false);
        };
        let (removed, _) = entry.remove();
        shard.live -= 1;
        let old_bytes = removed.row.approx_bytes() as u64;
        shard.approx_bytes = shard.approx_bytes.saturating_sub(old_bytes);
        Some(true)
    }

    /// Delete row by key (`ets:delete/2`) without cloning the removed payload.
    pub fn delete(&self, key: KeyRef<'_>) -> Result<bool, EtsError> {
        if let KeyRef::U64(k) = key {
            if let Some(ok) = self.delete_u64_fast(k) {
                return Ok(ok);
            }
        }
        let h = self.hash_key_ref(key)?;
        let fixed = self.fix_count.load(Ordering::Acquire) > 0;
        let mut shard_guard = self.shards[self.shard_idx(h)].0.write();
        shard_guard.bump_epoch_mut();
        let shard = &mut *shard_guard;
        let schema = &self.schema;
        if fixed {
            let Some(existing) = shard
                .table
                .find_mut(h, |e| e.hash == h && !e.is_tombstone() && e.row.key_eq_ref(schema, key))
            else {
                return Ok(false);
            };
            let old_bytes = existing.row.approx_bytes() as u64;
            existing.set_version(0);
            shard.live -= 1;
            shard.approx_bytes = shard.approx_bytes.saturating_sub(old_bytes);
            shard.has_tombstones = true;
            return Ok(true);
        }
        let Ok(entry) = shard
            .table
            .find_entry(h, |e| e.hash == h && !e.is_tombstone() && e.row.key_eq_ref(schema, key))
        else {
            return Ok(false);
        };
        let (removed, _) = entry.remove();
        shard.live -= 1;
        let old_bytes = removed.row.approx_bytes() as u64;
        shard.approx_bytes = shard.approx_bytes.saturating_sub(old_bytes);
        Ok(true)
    }

    /// Delete row only if the entire stored row matches `row` (`ets:delete_object/2`).
    pub fn delete_object(&self, row: &RowPayload) -> bool {
        let h = self.hash_row(row);
        let fixed = self.fix_count.load(Ordering::Acquire) > 0;
        let mut shard_guard = self.shards[self.shard_idx(h)].0.write();
        shard_guard.bump_epoch_mut();
        let shard = &mut *shard_guard;
        let schema = &self.schema;
        if fixed {
            let Some(existing) = shard
                .table
                .find_mut(h, |e| e.hash == h && !e.is_tombstone() && e.row.row_eq_payload(schema, row))
            else {
                return false;
            };
            let old_bytes = existing.row.approx_bytes() as u64;
            existing.set_version(0);
            shard.live -= 1;
            shard.approx_bytes = shard.approx_bytes.saturating_sub(old_bytes);
            shard.has_tombstones = true;
            return true;
        }
        let Ok(entry) = shard
            .table
            .find_entry(h, |e| e.hash == h && !e.is_tombstone() && e.row.row_eq_payload(schema, row))
        else {
            return false;
        };
        let (removed, _) = entry.remove();
        shard.live -= 1;
        let old_bytes = removed.row.approx_bytes() as u64;
        shard.approx_bytes = shard.approx_bytes.saturating_sub(old_bytes);
        true
    }

    /// Remove all entries from the table (`ets:delete_all_objects/1`).
    pub fn delete_all_objects(&self) -> usize {
        let mut removed = 0usize;
        for s in self.shards.iter() {
            let mut shard = s.0.write();
            if shard.live > 0 || shard.has_tombstones { shard.bump_epoch_mut(); }
            removed += shard.live;
            shard.table.clear();
            shard.live = 0;
            shard.approx_bytes = 0;
            shard.has_tombstones = false;
        }
        removed
    }

    /// Fix or unfix the table for safe concurrent `first`/`next` traversal (`ets:safe_fixtable/2`).
    pub fn safe_fixtable(&self, fix: bool) {
        if fix {
            self.fix_count.fetch_add(1, Ordering::AcqRel);
        } else {
            let mut cur = self.fix_count.load(Ordering::Acquire);
            while cur > 0 {
                match self.fix_count.compare_exchange_weak(
                    cur,
                    cur - 1,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                ) {
                    Ok(_) => {
                        if cur == 1 {
                            for s in self.shards.iter() {
                                let mut shard = s.0.write();
                                shard.sweep_tombstones();
                            }
                        }
                        break;
                    }
                    Err(actual) => cur = actual,
                }
            }
        }
    }

    /// Return the first live row and a cursor for `next` (`ets:first/1`).
    pub fn first(&self) -> Option<(SetCursor, RowPayload)> {
        self.next_from(0, 0)
    }

    /// Return the next live row after `cursor` (`ets:next/2`).
    pub fn next(&self, cursor: SetCursor) -> Option<(SetCursor, RowPayload)> {
        self.next_from(cursor.shard, cursor.index + 1)
    }

    fn next_from(&self, start_shard: usize, start_idx: usize) -> Option<(SetCursor, RowPayload)> {
        for shard_idx in start_shard..self.shards.len() {
            let shard = self.shards[shard_idx].0.read();
            let skip = if shard_idx == start_shard { start_idx } else { 0 };
            for (i, entry) in shard.table.iter().enumerate().skip(skip) {
                if !entry.is_tombstone() {
                    return Some((SetCursor { shard: shard_idx, index: i }, entry.row.to_payload()));
                }
            }
        }
        None
    }

    /// Fold across all live rows (`ets:foldl/3`).
    pub fn foldl<A, F>(&self, mut acc: A, mut f: F) -> A
    where
        F: FnMut(&RowPayload, A) -> A,
    {
        for s in self.shards.iter() {
            let shard = s.0.read();
            for entry in shard.table.iter() {
                if !entry.is_tombstone() {
                    let p = entry.row.to_payload();
                    acc = f(&p, acc);
                }
            }
        }
        acc
    }

    /// Export all live rows (`ets:tab2list/1`).
    pub fn tab2list(&self) -> Vec<RowPayload> {
        let mut out = Vec::with_capacity(self.len());
        for s in self.shards.iter() {
            let shard = s.0.read();
            for entry in shard.table.iter() {
                if !entry.is_tombstone() {
                    out.push(entry.row.to_payload());
                }
            }
        }
        out
    }

    /// Pushed-down filter returning full matching rows (`ets:select/2`).
    pub fn select(&self, filter: &RowFilter, limit: usize) -> Vec<RowPayload> {
        let mut out = Vec::new();
        if limit == 0 {
            return out;
        }
        let schema = &self.schema;
        for s in self.shards.iter() {
            let shard = s.0.read();
            for entry in shard.table.iter() {
                if !entry.is_tombstone() && filter.matches(schema, &entry.row) {
                    out.push(entry.row.to_payload());
                    if out.len() >= limit {
                        return out;
                    }
                }
            }
        }
        out
    }

    /// Pushed-down paginated filter with a stateless continuation cursor (`cursor == 0` starts at shard 0).
    /// Uses a lazy per-shard epoch-validated snapshot cache so multi-page traversal over large shards
    /// achieves O(1) cursor positioning (O(m) total instead of O(m^2 / page_size)) without affecting
    /// `lookup` / `insert` / `delete` hot paths.
    pub fn select_page(&self, filter: &RowFilter, limit: usize, cursor: u64) -> super::SelectPage {
        let mut out = Vec::new();
        if limit == 0 {
            return super::SelectPage { rows: out, continuation: None };
        }
        let start_shard = (cursor >> 32) as usize;
        let start_offset = (cursor & 0xffff_ffff) as usize;
        let schema = &self.schema;
        let shard_count = self.shards.len();
        for s_idx in start_shard..shard_count {
            let shard = self.shards[s_idx].0.read();
            let skip = if s_idx == start_shard { start_offset } else { 0 };
            let table_len = shard.table.len();
            if skip >= table_len {
                continue;
            }
            // Small shards that fit completely in the remaining page budget take the zero-allocation path.
            if skip == 0 && table_len <= limit - out.len() {
                for entry in shard.table.iter() {
                    if !entry.is_tombstone() && filter.matches(schema, &entry.row) {
                        out.push(entry.row.to_payload());
                        if out.len() >= limit {
                            let next_cursor = if s_idx + 1 < shard_count {
                                Some(((s_idx + 1) as u64) << 32)
                            } else {
                                None
                            };
                            return super::SelectPage { rows: out, continuation: next_cursor };
                        }
                    }
                }
                continue;
            }

            let epoch = shard.mutation_epoch.load(Ordering::Acquire);
            // Try O(1) indexed lookup from cached shard snapshot if epoch matches.
            {
                let mut cache_guard = self.page_cache.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(cpos) = cache_guard
                    .iter()
                    .position(|c| c.shard_idx == s_idx && c.epoch == epoch)
                {
                    let total = cache_guard[cpos].entries.len();
                    for (rel_idx, maybe_row) in cache_guard[cpos].entries[skip..].iter().enumerate() {
                        let entry_idx = skip + rel_idx;
                        if let Some(row) = maybe_row {
                            if filter.matches(schema, row) {
                                out.push(row.clone());
                                if out.len() >= limit {
                                    let next_cursor = if entry_idx + 1 < total {
                                        Some(((s_idx as u64) << 32) | ((entry_idx + 1) as u64))
                                    } else {
                                        cache_guard.swap_remove(cpos);
                                        if s_idx + 1 < shard_count {
                                            Some(((s_idx + 1) as u64) << 32)
                                        } else {
                                            None
                                        }
                                    };
                                    return super::SelectPage { rows: out, continuation: next_cursor };
                                }
                            }
                        }
                    }
                    cache_guard.swap_remove(cpos);
                    continue;
                }
            }

            // Cache miss or stale epoch: materialize this shard once in O(m_s) so subsequent
            // pages within this shard index in O(1).
            let mut entries = Vec::with_capacity(table_len);
            for entry in shard.table.iter() {
                if entry.is_tombstone() {
                    entries.push(None);
                } else {
                    entries.push(Some(entry.row.to_payload()));
                }
            }
            let total = entries.len();
            for (rel_idx, maybe_row) in entries[skip..].iter().enumerate() {
                let entry_idx = skip + rel_idx;
                if let Some(row) = maybe_row {
                    if filter.matches(schema, row) {
                        out.push(row.clone());
                        if out.len() >= limit {
                            let next_cursor = if entry_idx + 1 < total {
                                let mut cache_guard = self.page_cache.lock().unwrap_or_else(|e| e.into_inner());
                                if let Some(pos) = cache_guard.iter().position(|c| c.shard_idx == s_idx) {
                                    cache_guard.swap_remove(pos);
                                } else if cache_guard.len() >= 4 {
                                    cache_guard.remove(0);
                                }
                                cache_guard.push(CachedShardPage {
                                    shard_idx: s_idx,
                                    epoch,
                                    entries,
                                });
                                Some(((s_idx as u64) << 32) | ((entry_idx + 1) as u64))
                            } else if s_idx + 1 < shard_count {
                                Some(((s_idx + 1) as u64) << 32)
                            } else {
                                None
                            };
                            return super::SelectPage { rows: out, continuation: next_cursor };
                        }
                    }
                }
            }
        }
        super::SelectPage { rows: out, continuation: None }
    }

    /// Pushed-down filter returning only projected columns (`ets:select/2` with projection).
    pub fn select_cols(
        &self,
        filter: &RowFilter,
        cols: &[usize],
        limit: usize,
    ) -> Result<Vec<Vec<CellValue>>, EtsError> {
        for &c in cols {
            let _ = self.schema.col_desc(c)?;
        }
        let mut out = Vec::new();
        if limit == 0 {
            return Ok(out);
        }
        let schema = &self.schema;
        for s in self.shards.iter() {
            let shard = s.0.read();
            for entry in shard.table.iter() {
                if !entry.is_tombstone() && filter.matches(schema, &entry.row) {
                    out.push(project_cols(schema, &entry.row, cols)?);
                    if out.len() >= limit {
                        return Ok(out);
                    }
                }
            }
        }
        Ok(out)
    }

    /// Zero-copy pushed-down count (`ets:select_count/2`).
    pub fn select_count(&self, filter: &RowFilter) -> usize {
        let mut count = 0usize;
        let schema = &self.schema;
        for s in self.shards.iter() {
            let shard = s.0.read();
            for entry in shard.table.iter() {
                if !entry.is_tombstone() && filter.matches(schema, &entry.row) {
                    count += 1;
                }
            }
        }
        count
    }

    /// Zero-copy pushed-down delete (`ets:select_delete/2`).
    pub fn select_delete(&self, filter: &RowFilter) -> usize {
        let mut deleted = 0usize;
        let schema = &self.schema;
        for s in self.shards.iter() {
            let mut shard = s.0.write();
            let fixed = self.fix_count.load(Ordering::Acquire) > 0;
            shard.bump_epoch_mut();
            let mut local_freed = 0u64;
            if fixed {
                let mut local_del = 0usize;
                for entry in shard.table.iter_mut() {
                    if !entry.is_tombstone() && filter.matches(schema, &entry.row) {
                        local_freed += entry.row.approx_bytes() as u64;
                        entry.set_version(0);
                        local_del += 1;
                    }
                }
                if local_del > 0 {
                    shard.live -= local_del;
                    shard.approx_bytes = shard.approx_bytes.saturating_sub(local_freed);
                    shard.has_tombstones = true;
                    deleted += local_del;
                }
            } else {
                let mut local_del = 0usize;
                shard.table.retain(|entry| {
                    if !entry.is_tombstone() && filter.matches(schema, &entry.row) {
                        local_freed += entry.row.approx_bytes() as u64;
                        local_del += 1;
                        false
                    } else {
                        true
                    }
                });
                shard.live -= local_del;
                shard.approx_bytes = shard.approx_bytes.saturating_sub(local_freed);
                deleted += local_del;
            }
        }
        deleted
    }

    /// Pushed-down in-place conditional column update (`ets:select_replace/2`).
    pub fn select_replace(
        &self,
        filter: &RowFilter,
        updates: &[(usize, CellValue)],
    ) -> Result<usize, EtsError> {
        self.schema.validate_updates(updates)?;
        let mut replaced = 0usize;
        let schema = &self.schema;
        for s in self.shards.iter() {
            let mut shard_guard = s.0.write();
            let shard = &mut *shard_guard;
            let mut delta_add = 0u64;
            let mut delta_sub = 0u64;
            let mut local_replaced = 0usize;
            for entry in shard.table.iter_mut() {
                if !entry.is_tombstone() && filter.matches(schema, &entry.row) {
                    let old_b = entry.row.approx_bytes() as u64;
                    for (col, val) in updates {
                        entry.row.set_col(schema, *col, val.clone())?;
                    }
                    let new_b = entry.row.approx_bytes() as u64;
                    if new_b >= old_b {
                        delta_add += new_b - old_b;
                    } else {
                        delta_sub += old_b - new_b;
                    }
                    entry.bump_version_in_epoch(&shard.next_version);
                    local_replaced += 1;
                }
            }
            if local_replaced > 0 {
                shard.adjust_bytes(delta_sub, delta_add);
                shard.bump_epoch_mut();
                replaced += local_replaced;
            }
        }
        Ok(replaced)
    }

    pub fn len(&self) -> usize {
        self.shards.iter().map(|s| s.0.read().live).sum()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn approx_bytes(&self) -> usize {
        self.shards.iter().map(|s| s.0.read().approx_bytes as usize).sum()
    }

    pub fn info(&self) -> EtsInfo {
        EtsInfo {
            kind: EtsTableKind::Set,
            len: self.len(),
            approx_bytes: self.approx_bytes(),
            shards: self.shards.len(),
            key_cols: self.schema.key_cols.len(),
            col_count: self.schema.cols.len(),
            fixed: self.fix_count.load(Ordering::Acquire) > 0,
        }
    }

}
