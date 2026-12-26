//! `EtsOrderedSet`: unbounded, partitioned sorted B-tree-leaf table storing complete `RowEntry`
//! objects in native key order (supports scalar, bytes, Term, and composite tuple keys).
//!
//! - Leaf partitions store contiguous sorted `Vec<RowEntry>` (cache-friendly binary search,
//!   zero key duplication, zero reassembly on `lookup`).
//! - Single-partition fast path (`has_split == false`) avoids the partition-directory lock on
//!   small/medium tables; large tables split into bounded leaves (`PARTITION_MAX = 256`) with
//!   independent per-partition `RwLock`s for concurrent writes and range scans.

use crate::ets::filter::{project_cols, RowFilter};
use crate::ets::row::{CellValue, ColSlot, CounterOp, KeyKind, KeyRef, RowEntry, RowPayload, RowSchema, StoredRow};
use crate::StripedRwLock;
use crate::ets::{EtsError, EtsInfo, EtsTableKind};
use std::cmp::Ordering;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering as AtomicOrdering};
use std::sync::{Arc, RwLock};

const PARTITION_MAX: usize = 256;

static NEXT_ETS_ORDERED_ID: AtomicU64 = AtomicU64::new(1);

struct EtsWalkCache {
    table_id: u64,
    epoch: u64,
    pos: usize,
    entries: Vec<RowPayload>,
    last_returned: Option<RowPayload>,
}

impl EtsWalkCache {
    const fn new() -> Self {
        Self { table_id: 0, epoch: 0, pos: 0, entries: Vec::new(), last_returned: None }
    }
}

thread_local! {
    static ETS_WALK_CACHE: std::cell::RefCell<EtsWalkCache> = const { std::cell::RefCell::new(EtsWalkCache::new()) };
}

struct PartitionData {
    entries: Vec<RowEntry>,
    /// Exclusive upper bound set when this partition splits (copies the right sibling's `min_row`).
    upper_bound: Option<RowPayload>,
    /// Marked true when `delete_all_objects` detaches non-root partitions so racing writers retry.
    detached: bool,
}

type CounterUpdateOutcome = (Vec<i64>, Option<(Arc<Partition>, bool, u64)>);

struct Partition {
    /// Minimum key sentinel (copied from the first entry when split; `None` for the root partition).
    min_row: Option<RowPayload>,
    data: RwLock<PartitionData>,
}

impl Partition {
    fn new(
        min_row: Option<RowPayload>,
        upper_bound: Option<RowPayload>,
        entries: Vec<RowEntry>,
    ) -> Self {
        Self {
            min_row,
            data: RwLock::new(PartitionData { entries, upper_bound, detached: false }),
        }
    }
}

#[repr(align(64))]
struct PaddedAtomicU64(AtomicU64);

impl PaddedAtomicU64 {
    #[inline(always)]
    const fn new(v: u64) -> Self {
        Self(AtomicU64::new(v))
    }
}

impl std::ops::Deref for PaddedAtomicU64 {
    type Target = AtomicU64;
    #[inline(always)]
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

pub struct EtsOrderedSet {
    table_id: u64,
    schema: Arc<RowSchema>,
    root: Arc<Partition>,
    has_split: AtomicBool,
    partitions: StripedRwLock<Vec<Arc<Partition>>>,
    fix_count: AtomicU32,
    walk_cached: AtomicBool,
    mutation_epoch: PaddedAtomicU64,
    next_version: PaddedAtomicU64,
    total_len: PaddedAtomicU64,
    total_approx_bytes: PaddedAtomicU64,
}

impl EtsOrderedSet {
    pub fn new(schema: Arc<RowSchema>) -> Self {
        let root = Arc::new(Partition::new(None, None, Vec::new()));
        Self {
            table_id: NEXT_ETS_ORDERED_ID.fetch_add(1, AtomicOrdering::Relaxed),
            schema,
            partitions: StripedRwLock::new(vec![Arc::clone(&root)]),
            root,
            has_split: AtomicBool::new(false),
            fix_count: AtomicU32::new(0),
            walk_cached: AtomicBool::new(false),
            mutation_epoch: PaddedAtomicU64::new(0),
            next_version: PaddedAtomicU64::new(1),
            total_len: PaddedAtomicU64::new(0),
            total_approx_bytes: PaddedAtomicU64::new(0),
        }
    }

    #[inline(always)]
    pub fn schema(&self) -> &RowSchema {
        &self.schema
    }

    /// W3-02: Only bump global `mutation_epoch` when a thread-local walk cache has been populated,
    /// avoiding unconditional cross-core cache-line bouncing on concurrent writes.
    #[inline(always)]
    fn bump_mutation_epoch(&self) {
        if self.walk_cached.load(AtomicOrdering::Acquire)
            && self.walk_cached.swap(false, AtomicOrdering::SeqCst)
        {
            self.mutation_epoch.fetch_add(1, AtomicOrdering::SeqCst);
        }
    }

    #[inline(always)]
    fn alloc_version(&self) -> u64 {
        self.bump_mutation_epoch();
        loop {
            let v = self.next_version.fetch_add(1, AtomicOrdering::Relaxed);
            if v != 0 {
                return v;
            }
        }
    }

    #[inline]
    fn locate_partition_for_ref(&self, key: KeyRef<'_>) -> Arc<Partition> {
        if !self.has_split.load(AtomicOrdering::Acquire) {
            return Arc::clone(&self.root);
        }
        let dir = self.partitions.read();
        let idx = find_partition_idx_ref(&dir, &self.schema, key);
        Arc::clone(&dir[idx])
    }

    #[inline]
    fn locate_partition_for_row(&self, row: &RowPayload) -> Arc<Partition> {
        if !self.has_split.load(AtomicOrdering::Acquire) {
            return Arc::clone(&self.root);
        }
        let dir = self.partitions.read();
        let idx = find_partition_idx_row(&dir, &self.schema, row);
        Arc::clone(&dir[idx])
    }

    #[inline]
    fn bsearch_ref(&self, entries: &[RowEntry], key: KeyRef<'_>) -> Result<usize, usize> {
        match (&self.schema.key_kind, key) {
            (KeyKind::SingleU64 { slot }, KeyRef::U64(k)) => {
                let s = *slot as usize;
                entries.binary_search_by(|e| e.row.fixed_at(s).cmp(&k))
            }
            (KeyKind::SingleI64 { slot }, KeyRef::I64(k)) => {
                let s = *slot as usize;
                entries.binary_search_by(|e| (e.row.fixed_at(s) as i64).cmp(&k))
            }
            _ => entries.binary_search_by(|e| e.row.key_cmp_ref(&self.schema, key)),
        }
    }

    #[inline]
    fn bsearch_row(&self, entries: &[RowEntry], row: &RowPayload) -> Result<usize, usize> {
        match self.schema.key_kind {
            KeyKind::SingleU64 { slot } => {
                let s = slot as usize;
                let k = row.fixed_at(s);
                entries.binary_search_by(|e| e.row.fixed_at(s).cmp(&k))
            }
            KeyKind::SingleI64 { slot } => {
                let s = slot as usize;
                let k = row.fixed_at(s) as i64;
                entries.binary_search_by(|e| (e.row.fixed_at(s) as i64).cmp(&k))
            }
            _ => entries.binary_search_by(|e| e.row.key_cmp_row(&self.schema, row)),
        }
    }

    /// Lock the target partition for reading a validated `KeyRef`, retrying if a concurrent split
    /// moved `key` into a right sibling before we acquired the leaf lock.
    #[inline]
    fn with_part_read_ref<R>(&self, key: KeyRef<'_>, f: impl FnOnce(&[RowEntry]) -> R) -> R {
        if !self.has_split.load(AtomicOrdering::Acquire) {
            let guard = self.root.data.read().unwrap_or_else(|p| p.into_inner());
            if guard.upper_bound.is_none() && !guard.detached {
                return f(&guard.entries);
            }
        }
        loop {
            let part = self.locate_partition_for_ref(key);
            let guard = part.data.read().unwrap_or_else(|p| p.into_inner());
            if guard.detached {
                drop(guard);
                continue;
            }
            if let Some(ub) = &guard.upper_bound {
                if ub.key_cmp_ref(&self.schema, key) != Ordering::Greater {
                    drop(guard);
                    continue;
                }
            }
            return f(&guard.entries);
        }
    }

    /// Lock the target partition for writing a validated `KeyRef`, retrying on concurrent split/clear.
    #[inline]
    fn with_part_write_ref<R>(
        &self,
        key: KeyRef<'_>,
        f: impl FnOnce(&Arc<Partition>, &mut Vec<RowEntry>) -> R,
    ) -> R {
        loop {
            let part = self.locate_partition_for_ref(key);
            let mut guard = part.data.write().unwrap_or_else(|p| p.into_inner());
            if guard.detached {
                drop(guard);
                continue;
            }
            if let Some(ub) = &guard.upper_bound {
                if ub.key_cmp_ref(&self.schema, key) != Ordering::Greater {
                    drop(guard);
                    continue;
                }
            }
            return f(&part, &mut guard.entries);
        }
    }

    /// Lock the target partition for writing a `RowPayload`, retrying on concurrent split/clear.
    #[inline]
    fn with_part_write_row<R>(
        &self,
        row: &RowPayload,
        f: impl FnOnce(&Arc<Partition>, &mut Vec<RowEntry>) -> R,
    ) -> R {
        loop {
            let part = self.locate_partition_for_row(row);
            let mut guard = part.data.write().unwrap_or_else(|p| p.into_inner());
            if guard.detached {
                drop(guard);
                continue;
            }
            if let Some(ub) = &guard.upper_bound {
                if ub.key_cmp_row(&self.schema, row) != Ordering::Greater {
                    drop(guard);
                    continue;
                }
            }
            return f(&part, &mut guard.entries);
        }
    }

    fn maybe_split(&self, target: &Arc<Partition>) {
        let mut dir = self.partitions.write();
        let Some(pos) = dir.iter().position(|p| Arc::ptr_eq(p, target)) else {
            return;
        };
        let mut guard = target.data.write().unwrap_or_else(|p| p.into_inner());
        if guard.entries.len() <= PARTITION_MAX {
            return;
        }
        let mid = guard.entries.len() / 2;
        let right_entries = guard.entries.split_off(mid);
        let right_min = right_entries.first().map(|e| e.row.to_payload());
        let prev_upper = guard.upper_bound.take();
        guard.upper_bound = right_min.clone();
        let right = Arc::new(Partition::new(right_min, prev_upper, right_entries));
        dir.insert(pos + 1, right);
        self.has_split.store(true, AtomicOrdering::Release);
        drop(guard);
        drop(dir);
    }

    /// W3-02: Reclaim empty non-root partitions after deletions so range scans do not
    /// traverse thousands of empty shells after bulk delete workloads.
    fn try_remove_empty_partition(&self, target: &Arc<Partition>) {
        if target.min_row.is_none() || self.fix_count.load(AtomicOrdering::Acquire) > 0 {
            return;
        }
        let mut dir = self.partitions.write();
        let Some(pos) = dir.iter().position(|p| Arc::ptr_eq(p, target)) else {
            return;
        };
        if pos == 0 {
            return;
        }
        let prev = Arc::clone(&dir[pos - 1]);
        let mut prev_guard = prev.data.write().unwrap_or_else(|p| p.into_inner());
        let mut target_guard = target.data.write().unwrap_or_else(|p| p.into_inner());
        if target_guard.detached || !target_guard.entries.is_empty() {
            return;
        }
        prev_guard.upper_bound = target_guard.upper_bound.take();
        target_guard.detached = true;
        drop(target_guard);
        drop(prev_guard);
        dir.remove(pos);
        if dir.len() == 1 {
            self.has_split.store(false, AtomicOrdering::Release);
        }
        drop(dir);
        self.bump_mutation_epoch();
    }

    /// Insert or replace a complete row (`ets:insert/2`).
    pub fn insert(&self, row: RowPayload) -> bool {
        let new_bytes = row.approx_bytes() as u64;
        let mut row_opt = Some(row);
        let outcome: Option<(Arc<Partition>, bool)> = loop {
            let row_ref = row_opt.as_ref().unwrap();
            let part = self.locate_partition_for_row(row_ref);
            let mut guard = part.data.write().unwrap_or_else(|p| p.into_inner());
            if guard.detached {
                drop(guard);
                continue;
            }
            if let Some(ub) = &guard.upper_bound {
                if ub.key_cmp_row(&self.schema, row_ref) != Ordering::Greater {
                    drop(guard);
                    continue;
                }
            }
            let row = row_opt.take().unwrap();
            match self.bsearch_row(&guard.entries, &row) {
                Ok(idx) => {
                    let old_bytes = guard.entries[idx].row.approx_bytes() as u64;
                    guard.entries[idx].row = StoredRow::from_payload(row);
                    guard.entries[idx].set_version_atomic(self.alloc_version());
                    self.adjust_bytes(old_bytes, new_bytes);
                    drop(guard);
                    break None;
                }
                Err(idx) => {
                    let version = self.alloc_version();
                    guard.entries.insert(idx, RowEntry::new(0, version, row));
                    let needs_split = guard.entries.len() > PARTITION_MAX;
                    self.total_len.fetch_add(1, AtomicOrdering::Relaxed);
                    self.total_approx_bytes.fetch_add(new_bytes, AtomicOrdering::Relaxed);
                    drop(guard);
                    break Some((part, needs_split));
                }
            }
        };
        if let Some((part, needs_split)) = outcome {
            if needs_split {
                self.maybe_split(&part);
            }
        }
        true
    }

    /// Insert only if key is absent (`ets:insert_new/2`).
    pub fn insert_new(&self, row: RowPayload) -> bool {
        let new_bytes = row.approx_bytes() as u64;
        let mut row_opt = Some(row);
        let outcome: Option<(Arc<Partition>, bool)> = loop {
            let row_ref = row_opt.as_ref().unwrap();
            let part = self.locate_partition_for_row(row_ref);
            let mut guard = part.data.write().unwrap_or_else(|p| p.into_inner());
            if guard.detached {
                drop(guard);
                continue;
            }
            if let Some(ub) = &guard.upper_bound {
                if ub.key_cmp_row(&self.schema, row_ref) != Ordering::Greater {
                    drop(guard);
                    continue;
                }
            }
            match self.bsearch_row(&guard.entries, row_ref) {
                Ok(_) => return false,
                Err(idx) => {
                    let row = row_opt.take().unwrap();
                    let version = self.alloc_version();
                    guard.entries.insert(idx, RowEntry::new(0, version, row));
                    let needs_split = guard.entries.len() > PARTITION_MAX;
                    self.total_len.fetch_add(1, AtomicOrdering::Relaxed);
                    self.total_approx_bytes.fetch_add(new_bytes, AtomicOrdering::Relaxed);
                    drop(guard);
                    break Some((part, needs_split));
                }
            }
        };
        if let Some((part, needs_split)) = outcome {
            if needs_split {
                self.maybe_split(&part);
            }
        }
        true
    }

    pub fn insert_many(&self, rows: Vec<RowPayload>) -> usize {
        let n = rows.len();
        for row in rows {
            self.insert(row);
        }
        n
    }

    /// Point lookup (`ets:lookup/2`).
    #[inline]
    pub fn lookup(&self, key: KeyRef<'_>) -> Option<RowPayload> {
        if self.schema.validate_key_ref(key).is_err() {
            return None;
        }
        self.with_part_read_ref(key, |entries| {
            self.bsearch_ref(entries, key).ok().map(|i| entries[i].row.to_payload())
        })
    }

    #[inline]
    /// Typed versioned lookup returning `VersionedRow { version, row }`.
    pub fn lookup_versioned_row(&self, key: KeyRef<'_>) -> Option<super::VersionedRow> {
        self.lookup_versioned(key)
            .map(|(version, row)| super::VersionedRow { version, row })
    }

    pub fn lookup_versioned(&self, key: KeyRef<'_>) -> Option<(u64, RowPayload)> {
        if self.schema.validate_key_ref(key).is_err() {
            return None;
        }
        self.with_part_read_ref(key, |entries| {
            self.bsearch_ref(entries, key)
                .ok()
                .map(|i| (entries[i].version(), entries[i].row.to_payload()))
        })
    }

    pub fn compare_exchange(&self, expected_version: u64, row: RowPayload) -> bool {
        if expected_version == 0 {
            return false;
        }
        let new_bytes = row.approx_bytes() as u64;
        let mut row_opt = Some(row);
        let old_bytes_opt = loop {
            let row_ref = row_opt.as_ref().unwrap();
            let part = self.locate_partition_for_row(row_ref);
            let mut guard = part.data.write().unwrap_or_else(|p| p.into_inner());
            if guard.detached {
                drop(guard);
                continue;
            }
            if let Some(ub) = &guard.upper_bound {
                if ub.key_cmp_row(&self.schema, row_ref) != Ordering::Greater {
                    drop(guard);
                    continue;
                }
            }
            let Ok(idx) = self.bsearch_row(&guard.entries, row_ref) else {
                return false;
            };
            if guard.entries[idx].version() != expected_version {
                return false;
            }
            let row = row_opt.take().unwrap();
            let old_bytes = guard.entries[idx].row.approx_bytes() as u64;
            guard.entries[idx].row = StoredRow::from_payload(row);
            guard.entries[idx].set_version_atomic(self.alloc_version());
            self.adjust_bytes(old_bytes, new_bytes);
            drop(guard);
            break true;
        };
        old_bytes_opt
    }

    /// Zero-copy existence check (`ets:member/2`).
    #[inline]
    pub fn member(&self, key: KeyRef<'_>) -> bool {
        if self.schema.validate_key_ref(key).is_err() {
            return false;
        }
        self.with_part_read_ref(key, |entries| self.bsearch_ref(entries, key).is_ok())
    }

    /// Single-column read (`ets:lookup_element/3`).
    #[inline]
    pub fn lookup_element(&self, key: KeyRef<'_>, col: usize) -> Result<Option<CellValue>, EtsError> {
        self.schema.validate_key_ref(key)?;
        let _ = self.schema.col_desc(col)?;
        self.with_part_read_ref(key, |entries| match self.bsearch_ref(entries, key) {
            Ok(i) => Ok(Some(entries[i].row.get_col(&self.schema, col)?)),
            Err(_) => Ok(None),
        })
    }

    /// In-place single-column update (`ets:update_element/3`).
    pub fn update_element(
        &self,
        key: KeyRef<'_>,
        col: usize,
        val: CellValue,
    ) -> Result<bool, EtsError> {
        self.schema.validate_key_ref(key)?;
        if self.schema.is_key_col(col) {
            return Err(EtsError::ImmutableKeyColumn(col));
        }
        let desc = self.schema.col_desc(col)?;
        if let (ColSlot::Fixed { slot, .. }, CellValue::Scalar(v)) = (desc.slot, &val) {
            return self.with_part_write_ref(key, |_, entries| {
                let Ok(idx) = self.bsearch_ref(entries, key) else {
                    return Ok(false);
                };
                entries[idx].row.fixed_atomic(slot as usize).store(*v, AtomicOrdering::Release);
                entries[idx].set_version_atomic(self.alloc_version());
                Ok(true)
            });
        }
        let mut val_opt = Some(val);
        let delta = self.with_part_write_ref(key, |_, entries| -> Result<Option<(u64, u64)>, EtsError> {
            let Ok(idx) = self.bsearch_ref(entries, key) else {
                return Ok(None);
            };
            let old_bytes = entries[idx].row.approx_bytes() as u64;
            entries[idx].row.set_col(&self.schema, col, val_opt.take().unwrap())?;
            let new_bytes = entries[idx].row.approx_bytes() as u64;
            entries[idx].set_version_atomic(self.alloc_version());
            Ok(Some((old_bytes, new_bytes)))
        })?;
        if let Some((old_bytes, new_bytes)) = delta {
            self.adjust_bytes(old_bytes, new_bytes);
            Ok(true)
        } else {
            Ok(false)
        }
    }

    pub fn update_elements(
        &self,
        key: KeyRef<'_>,
        updates: &[(usize, CellValue)],
    ) -> Result<bool, EtsError> {
        self.schema.validate_key_ref(key)?;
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
        let delta = self.with_part_write_ref(key, |_, entries| -> Result<Option<(u64, u64)>, EtsError> {
            let Ok(idx) = self.bsearch_ref(entries, key) else {
                return Ok(None);
            };
            let old_bytes = entries[idx].row.approx_bytes() as u64;
            let mut staged = StoredRow::from_payload(entries[idx].row.to_payload());
            for (col, val) in updates {
                staged.set_col(&self.schema, *col, val.clone())?;
            }
            let new_bytes = staged.approx_bytes() as u64;
            entries[idx].row = staged;
            entries[idx].set_version_atomic(self.alloc_version());
            Ok(Some((old_bytes, new_bytes)))
        })?;
        if let Some((old_bytes, new_bytes)) = delta {
            self.adjust_bytes(old_bytes, new_bytes);
            Ok(true)
        } else {
            Ok(false)
        }
    }

    /// Atomic in-place counter update (`ets:update_counter/3`).
    pub fn update_counter(&self, key: KeyRef<'_>, op: CounterOp) -> Result<i64, EtsError> {
        self.schema.validate_key_ref(key)?;
        self.with_part_write_ref(key, |_, entries| {
            let Ok(idx) = self.bsearch_ref(entries, key) else {
                return Err(EtsError::KeyNotFound);
            };
            let next = entries[idx].row.apply_counter_atomic(&self.schema, op)?;
            entries[idx].set_version_atomic(self.alloc_version());
            Ok(next)
        })
    }

    /// Atomic multi-column counter update with optional default row (`ets:update_counter/4`).
    pub fn update_counters_default(
        &self,
        key: KeyRef<'_>,
        ops: &[CounterOp],
        default_row: Option<RowPayload>,
    ) -> Result<Vec<i64>, EtsError> {
        self.schema.validate_key_ref(key)?;
        if let Some(ref row) = default_row {
            if !row.key_eq_ref(&self.schema, key) {
                return Err(EtsError::KeyKindMismatch);
            }
        }
        let mut default_opt = default_row;
        let outcome = self.with_part_write_ref(
            key,
            |part, entries| -> Result<CounterUpdateOutcome, EtsError> {
                match self.bsearch_ref(entries, key) {
                    Ok(idx) => {
                        let mut staged = entries[idx].row.to_payload();
                        let mut out = Vec::with_capacity(ops.len());
                        for &op in ops {
                            out.push(staged.apply_counter(&self.schema, op)?);
                        }
                        entries[idx].row = StoredRow::from_payload(staged);
                        entries[idx].set_version_atomic(self.alloc_version());
                        Ok((out, None))
                    }
                    Err(idx) => {
                        let Some(mut row) = default_opt.take() else {
                            return Err(EtsError::KeyNotFound);
                        };
                        let mut out = Vec::with_capacity(ops.len());
                        for &op in ops {
                            out.push(row.apply_counter(&self.schema, op)?);
                        }
                        let b = row.approx_bytes() as u64;
                        let version = self.alloc_version();
                        entries.insert(idx, RowEntry::new(0, version, row));
                        let needs_split = entries.len() > PARTITION_MAX;
                        self.total_len.fetch_add(1, AtomicOrdering::Relaxed);
                        self.total_approx_bytes.fetch_add(b, AtomicOrdering::Relaxed);
                        Ok((out, Some((Arc::clone(part), needs_split, b))))
                    }
                }
            },
        )?;
        if let Some((part, needs_split, _)) = outcome.1 {
            if needs_split {
                self.maybe_split(&part);
            }
        }
        Ok(outcome.0)
    }

    /// Atomic lookup-and-delete (`ets:take/2`).
    pub fn take(&self, key: KeyRef<'_>) -> Option<RowPayload> {
        if self.schema.validate_key_ref(key).is_err() {
            return None;
        }
        let (out, empty_part) = self.with_part_write_ref(key, |part, entries| {
            let Ok(idx) = self.bsearch_ref(entries, key) else {
                return (None, None);
            };
            let removed = entries.remove(idx);
            let old_bytes = removed.row.approx_bytes() as u64;
            let empty_part = if entries.is_empty() && part.min_row.is_some() {
                Some(Arc::clone(part))
            } else {
                None
            };
            self.bump_mutation_epoch();
            self.total_len.fetch_sub(1, AtomicOrdering::Relaxed);
            self.sub_bytes(old_bytes);
            (Some(removed.row.to_payload()), empty_part)
        });
        if let Some(part) = empty_part {
            self.try_remove_empty_partition(&part);
        }
        out
    }

    pub fn delete(&self, key: KeyRef<'_>) -> bool {
        if self.schema.validate_key_ref(key).is_err() {
            return false;
        }
        let (removed_ok, empty_part) = self.with_part_write_ref(key, |part, entries| {
            let Ok(idx) = self.bsearch_ref(entries, key) else {
                return (false, None);
            };
            let removed = entries.remove(idx);
            let old_bytes = removed.row.approx_bytes() as u64;
            let empty_part = if entries.is_empty() && part.min_row.is_some() {
                Some(Arc::clone(part))
            } else {
                None
            };
            self.bump_mutation_epoch();
            self.total_len.fetch_sub(1, AtomicOrdering::Relaxed);
            self.sub_bytes(old_bytes);
            (true, empty_part)
        });
        if let Some(part) = empty_part {
            self.try_remove_empty_partition(&part);
        }
        removed_ok
    }

    pub fn delete_object(&self, row: &RowPayload) -> bool {
        let (removed_ok, empty_part) = self.with_part_write_row(row, |part, entries| {
            let Ok(idx) = self.bsearch_row(entries, row) else {
                return (false, None);
            };
            if !entries[idx].row.row_eq_payload(&self.schema, row) {
                return (false, None);
            }
            let removed = entries.remove(idx);
            let old_bytes = removed.row.approx_bytes() as u64;
            let empty_part = if entries.is_empty() && part.min_row.is_some() {
                Some(Arc::clone(part))
            } else {
                None
            };
            self.bump_mutation_epoch();
            self.total_len.fetch_sub(1, AtomicOrdering::Relaxed);
            self.sub_bytes(old_bytes);
            (true, empty_part)
        });
        if let Some(part) = empty_part {
            self.try_remove_empty_partition(&part);
        }
        removed_ok
    }

    pub fn delete_all_objects(&self) -> usize {
        let mut dir = self.partitions.write();
        let mut count = 0usize;
        // Detach and clear non-root partitions first while root still retains its upper_bound,
        // subtracting exact per-partition counts/bytes under each partition lock so racing writers
        // can never insert out-of-range keys into root or have their counts clobbered by store(0).
        for part in dir.iter().skip(1) {
            let mut guard = part.data.write().unwrap_or_else(|p| p.into_inner());
            let local_len = guard.entries.len();
            let local_bytes: u64 = guard
                .entries
                .iter()
                .map(|e| e.row.approx_bytes() as u64)
                .sum();
            guard.entries.clear();
            guard.upper_bound = None;
            guard.detached = true;
            if local_len > 0 {
                self.total_len.fetch_sub(local_len as u64, AtomicOrdering::Relaxed);
                self.sub_bytes(local_bytes);
                count += local_len;
            }
        }
        // Now clear root and reset directory metadata while holding root's write lock so
        // subsequent writers observe a consistent single-partition state.
        if let Some(root) = dir.first().cloned() {
            let mut guard = root.data.write().unwrap_or_else(|p| p.into_inner());
            let local_len = guard.entries.len();
            let local_bytes: u64 = guard
                .entries
                .iter()
                .map(|e| e.row.approx_bytes() as u64)
                .sum();
            guard.entries.clear();
            guard.upper_bound = None;
            if local_len > 0 {
                self.total_len.fetch_sub(local_len as u64, AtomicOrdering::Relaxed);
                self.sub_bytes(local_bytes);
                count += local_len;
            }
            dir.truncate(1);
            self.has_split.store(false, AtomicOrdering::Release);
            self.mutation_epoch.fetch_add(1, AtomicOrdering::Release);
        }
        count
    }

    pub fn safe_fixtable(&self, fix: bool) {
        if fix {
            self.fix_count.fetch_add(1, AtomicOrdering::AcqRel);
        } else {
            let mut cur = self.fix_count.load(AtomicOrdering::Acquire);
            while cur > 0 {
                match self.fix_count.compare_exchange_weak(
                    cur,
                    cur - 1,
                    AtomicOrdering::AcqRel,
                    AtomicOrdering::Acquire,
                ) {
                    Ok(_) => break,
                    Err(actual) => cur = actual,
                }
            }
        }
    }

    /// Smallest row in key order (`ets:first/1`).
    pub fn first(&self) -> Option<RowPayload> {
        let dir = self.partitions.read();
        for part in dir.iter() {
            let guard = part.data.read().unwrap_or_else(|p| p.into_inner());
            let entries = &guard.entries;
            if let Some(first) = entries.first() {
                return Some(first.row.to_payload());
            }
        }
        None
    }

    /// Largest row in key order (`ets:last/1`).
    pub fn last(&self) -> Option<RowPayload> {
        let dir = self.partitions.read();
        for part in dir.iter().rev() {
            let guard = part.data.read().unwrap_or_else(|p| p.into_inner());
            let entries = &guard.entries;
            if let Some(last) = entries.last() {
                return Some(last.row.to_payload());
            }
        }
        None
    }

    /// Strictly greater row after `key` (`ets:next/2`), accelerated by an epoch-validated
    /// thread-local partition walk cache for O(1) sequential scans.
    pub fn next(&self, key: KeyRef<'_>) -> Option<RowPayload> {
        if self.schema.validate_key_ref(key).is_err() { return None; }
        let epoch = self.mutation_epoch.load(AtomicOrdering::Acquire);
        let (fast, is_sequential_followup) = ETS_WALK_CACHE.with(|cell| {
            let mut c = cell.borrow_mut();
            if c.table_id == self.table_id && c.epoch == epoch {
                if c.pos < c.entries.len() && c.entries[c.pos].key_eq_ref(&self.schema, key) {
                    c.pos += 1;
                    if c.pos < c.entries.len() {
                        return (Some(Some(c.entries[c.pos].clone())), false);
                    }
                    return (None, true);
                }
                if let Some(ref last) = c.last_returned {
                    if last.key_eq_ref(&self.schema, key) {
                        return (None, true);
                    }
                }
            }
            (None, false)
        });
        if let Some(hit) = fast {
            return hit;
        }

        self.walk_cached.store(true, AtomicOrdering::SeqCst);
        let epoch = self.mutation_epoch.load(AtomicOrdering::SeqCst);
        let dir = self.partitions.read();
        let start = find_partition_idx_ref(&dir, &self.schema, key);
        for (offset, part) in dir[start..].iter().enumerate() {
            let guard = part.data.read().unwrap_or_else(|p| p.into_inner());
            let entries = &guard.entries;
            let idx = if offset == 0 {
                match self.bsearch_ref(entries, key) {
                    Ok(i) => i + 1,
                    Err(i) => i,
                }
            } else {
                0
            };
            if idx < entries.len() {
                let result = entries[idx].row.to_payload();
                if is_sequential_followup && idx + 1 < entries.len() {
                    let tail: Vec<RowPayload> =
                        entries[idx..].iter().map(|e| e.row.to_payload()).collect();
                    ETS_WALK_CACHE.with(|cell| {
                        let mut c = cell.borrow_mut();
                        c.table_id = self.table_id;
                        c.epoch = epoch;
                        c.pos = 0;
                        c.entries = tail;
                        c.last_returned = None;
                    });
                } else {
                    ETS_WALK_CACHE.with(|cell| {
                        let mut c = cell.borrow_mut();
                        c.table_id = self.table_id;
                        c.epoch = epoch;
                        c.pos = 0;
                        c.entries.clear();
                        c.last_returned = Some(result.clone());
                    });
                }
                return Some(result);
            }
        }
        None
    }

    /// Strictly smaller row before `key` (`ets:prev/2`).
    pub fn prev(&self, key: KeyRef<'_>) -> Option<RowPayload> {
        if self.schema.validate_key_ref(key).is_err() { return None; }
        let dir = self.partitions.read();
        let start = find_partition_idx_ref(&dir, &self.schema, key);
        for idx in (0..=start).rev() {
            let data = dir[idx].data.read().unwrap_or_else(|p| p.into_inner());
            let entries = &data.entries;
            if idx == start {
                let pos = match self.bsearch_ref(entries, key) {
                    Ok(i) | Err(i) => i,
                };
                if pos > 0 {
                    return Some(entries[pos - 1].row.to_payload());
                }
            } else if let Some(last) = entries.last() {
                return Some(last.row.to_payload());
            }
        }
        None
    }

    /// Inclusive-start, inclusive-end ordered range query `[start_key, end_key]` with limit.
    pub fn range(&self, start_key: KeyRef<'_>, end_key: KeyRef<'_>, limit: usize) -> Vec<RowPayload> {
        if self.schema.validate_key_ref(start_key).is_err() || self.schema.validate_key_ref(end_key).is_err() { return Vec::new(); }
        let mut out = Vec::new();
        if limit == 0 {
            return out;
        }
        let dir = self.partitions.read();
        let start_part = find_partition_idx_ref(&dir, &self.schema, start_key);
        for (offset, part) in dir[start_part..].iter().enumerate() {
            let guard = part.data.read().unwrap_or_else(|p| p.into_inner());
            let entries = &guard.entries;
            let begin = if offset == 0 {
                match self.bsearch_ref(entries, start_key) {
                    Ok(i) | Err(i) => i,
                }
            } else {
                0
            };
            for e in &entries[begin..] {
                if e.row.key_cmp_ref(&self.schema, end_key) == Ordering::Greater {
                    return out;
                }
                out.push(e.row.to_payload());
                if out.len() >= limit {
                    return out;
                }
            }
        }
        out
    }

    /// Delete all rows in `[start_key, end_key]` inclusive.
    pub fn remove_range(&self, start_key: KeyRef<'_>, end_key: KeyRef<'_>) -> usize {
        if self.schema.validate_key_ref(start_key).is_err() || self.schema.validate_key_ref(end_key).is_err() { return 0; }
        let dir = self.partitions.read();
        let start_part = find_partition_idx_ref(&dir, &self.schema, start_key);
        let mut removed = 0usize;
        let mut freed = 0u64;
        for part in &dir[start_part..] {
            let mut guard = part.data.write().unwrap_or_else(|p| p.into_inner());
            let entries = &mut guard.entries;
            if let Some(first) = entries.first() {
                if first.row.key_cmp_ref(&self.schema, end_key) == Ordering::Greater {
                    break;
                }
            }
            let begin = match self.bsearch_ref(entries, start_key) {
                Ok(i) | Err(i) => i,
            };
            let end = match self.bsearch_ref(entries, end_key) {
                Ok(i) => i + 1,
                Err(i) => i,
            };
            if begin < end {
                for e in entries.drain(begin..end) {
                    freed += e.row.approx_bytes() as u64;
                    removed += 1;
                }
            }
        }
        if removed > 0 {
            self.mutation_epoch.fetch_add(1, AtomicOrdering::Release);
        self.total_len.fetch_sub(removed as u64, AtomicOrdering::Relaxed);
            self.sub_bytes(freed);
        }
        removed
    }

    pub fn foldl<A, F>(&self, mut acc: A, mut f: F) -> A
    where
        F: FnMut(&RowPayload, A) -> A,
    {
        let dir = self.partitions.read();
        for part in dir.iter() {
            let guard = part.data.read().unwrap_or_else(|p| p.into_inner());
            let entries = &guard.entries;
            for e in entries.iter() {
                let p = e.row.to_payload();
                acc = f(&p, acc);
            }
        }
        acc
    }

    pub fn foldr<A, F>(&self, mut acc: A, mut f: F) -> A
    where
        F: FnMut(&RowPayload, A) -> A,
    {
        let dir = self.partitions.read();
        for part in dir.iter().rev() {
            let guard = part.data.read().unwrap_or_else(|p| p.into_inner());
            let entries = &guard.entries;
            for e in entries.iter().rev() {
                let p = e.row.to_payload();
                acc = f(&p, acc);
            }
        }
        acc
    }

    pub fn tab2list(&self) -> Vec<RowPayload> {
        let mut out = Vec::with_capacity(self.len());
        let dir = self.partitions.read();
        for part in dir.iter() {
            let guard = part.data.read().unwrap_or_else(|p| p.into_inner());
            let entries = &guard.entries;
            for e in entries.iter() {
                out.push(e.row.to_payload());
            }
        }
        out
    }

    pub fn select(&self, filter: &RowFilter, limit: usize) -> Vec<RowPayload> {
        let mut out = Vec::new();
        if limit == 0 {
            return out;
        }
        let dir = self.partitions.read();
        for part in dir.iter() {
            let guard = part.data.read().unwrap_or_else(|p| p.into_inner());
            let entries = &guard.entries;
            for e in entries.iter() {
                if filter.matches(&self.schema, &e.row) {
                    out.push(e.row.to_payload());
                    if out.len() >= limit {
                        return out;
                    }
                }
            }
        }
        out
    }

    /// Pushed-down paginated filter with a stateless continuation cursor (`cursor == 0` starts at partition 0).
    pub fn select_page(&self, filter: &RowFilter, limit: usize, cursor: u64) -> super::SelectPage {
        let mut out = Vec::new();
        if limit == 0 {
            return super::SelectPage { rows: out, continuation: None };
        }
        let start_part = (cursor >> 32) as usize;
        let start_offset = (cursor & 0xffff_ffff) as usize;
        let dir = self.partitions.read();
        let part_count = dir.len();
        for p_idx in start_part..part_count {
            let guard = dir[p_idx].data.read().unwrap_or_else(|p| p.into_inner());
            let entries = &guard.entries;
            let skip = if p_idx == start_part { start_offset } else { 0 };
            for (entry_idx, e) in entries.iter().enumerate().skip(skip) {
                if filter.matches(&self.schema, &e.row) {
                    out.push(e.row.to_payload());
                    if out.len() >= limit {
                        let next_cursor = if entry_idx + 1 < entries.len() {
                            Some(((p_idx as u64) << 32) | ((entry_idx + 1) as u64))
                        } else if p_idx + 1 < part_count {
                            Some(((p_idx + 1) as u64) << 32)
                        } else {
                            None
                        };
                        return super::SelectPage { rows: out, continuation: next_cursor };
                    }
                }
            }
        }
        super::SelectPage { rows: out, continuation: None }
    }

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
        let dir = self.partitions.read();
        for part in dir.iter() {
            let guard = part.data.read().unwrap_or_else(|p| p.into_inner());
            let entries = &guard.entries;
            for e in entries.iter() {
                if filter.matches(&self.schema, &e.row) {
                    out.push(project_cols(&self.schema, &e.row, cols)?);
                    if out.len() >= limit {
                        return Ok(out);
                    }
                }
            }
        }
        Ok(out)
    }

    pub fn select_count(&self, filter: &RowFilter) -> usize {
        let mut count = 0usize;
        let dir = self.partitions.read();
        for part in dir.iter() {
            let guard = part.data.read().unwrap_or_else(|p| p.into_inner());
            let entries = &guard.entries;
            for e in entries.iter() {
                if filter.matches(&self.schema, &e.row) {
                    count += 1;
                }
            }
        }
        count
    }

    pub fn select_delete(&self, filter: &RowFilter) -> usize {
        let mut deleted = 0usize;
        let mut freed = 0u64;
        let dir = self.partitions.read();
        for part in dir.iter() {
            let mut guard = part.data.write().unwrap_or_else(|p| p.into_inner());
            let mut local_del = 0usize;
            let mut local_freed = 0u64;
            guard.entries.retain(|e| {
                if filter.matches(&self.schema, &e.row) {
                    local_freed += e.row.approx_bytes() as u64;
                    local_del += 1;
                    false
                } else {
                    true
                }
            });
            if local_del > 0 {
                self.mutation_epoch.fetch_add(1, AtomicOrdering::Release);
                self.total_len.fetch_sub(local_del as u64, AtomicOrdering::Relaxed);
                self.sub_bytes(local_freed);
                deleted += local_del;
                freed += local_freed;
            }
        }
        let _ = freed;
        deleted
    }

    pub fn select_replace(
        &self,
        filter: &RowFilter,
        updates: &[(usize, CellValue)],
    ) -> Result<usize, EtsError> {
        self.schema.validate_updates(updates)?;
        let mut replaced = 0usize;
        let dir = self.partitions.read();
        for part in dir.iter() {
            let mut guard = part.data.write().unwrap_or_else(|p| p.into_inner());
            let entries = &mut guard.entries;
            let mut add = 0u64;
            let mut sub = 0u64;
            for e in entries.iter_mut() {
                if filter.matches(&self.schema, &e.row) {
                    let old_b = e.row.approx_bytes() as u64;
                    for (col, val) in updates {
                        e.row.set_col(&self.schema, *col, val.clone())?;
                    }
                    let new_b = e.row.approx_bytes() as u64;
                    if new_b >= old_b {
                        add += new_b - old_b;
                    } else {
                        sub += old_b - new_b;
                    }
                    e.set_version_atomic(self.alloc_version());
                    replaced += 1;
                }
            }
            drop(guard);
            self.adjust_bytes(sub, add);
        }
        Ok(replaced)
    }

    pub fn len(&self) -> usize {
        self.total_len.load(AtomicOrdering::Relaxed) as usize
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn approx_bytes(&self) -> usize {
        self.total_approx_bytes.load(AtomicOrdering::Relaxed) as usize
    }

    pub fn info(&self) -> EtsInfo {
        let parts = self.partitions.read().len();
        EtsInfo {
            kind: EtsTableKind::OrderedSet,
            len: self.len(),
            approx_bytes: self.approx_bytes(),
            shards: parts,
            key_cols: self.schema.key_cols.len(),
            col_count: self.schema.cols.len(),
            fixed: self.fix_count.load(AtomicOrdering::Acquire) > 0,
        }
    }

    #[inline(always)]
    fn adjust_bytes(&self, old_bytes: u64, new_bytes: u64) {
        if new_bytes > old_bytes {
            self.total_approx_bytes.fetch_add(new_bytes - old_bytes, AtomicOrdering::Relaxed);
        } else if old_bytes > new_bytes {
            self.sub_bytes(old_bytes - new_bytes);
        }
    }

    #[inline(always)]
    fn sub_bytes(&self, amount: u64) {
        if amount == 0 {
            return;
        }
        let _ = self.total_approx_bytes.try_update(
            AtomicOrdering::Relaxed,
            AtomicOrdering::Relaxed,
            |cur| Some(cur.saturating_sub(amount)),
        );
    }
}

#[inline]
fn find_partition_idx_ref(dir: &[Arc<Partition>], schema: &RowSchema, key: KeyRef<'_>) -> usize {
    if dir.len() <= 1 {
        return 0;
    }
    let idx = dir[1..].partition_point(|p| {
        p.min_row
            .as_ref()
            .is_some_and(|min| min.key_cmp_ref(schema, key) != Ordering::Greater)
    });
    idx
}

#[inline]
fn find_partition_idx_row(dir: &[Arc<Partition>], schema: &RowSchema, row: &RowPayload) -> usize {
    if dir.len() <= 1 {
        return 0;
    }
    dir[1..].partition_point(|p| {
        p.min_row
            .as_ref()
            .is_some_and(|min| min.key_cmp_row(schema, row) != Ordering::Greater)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ets::row::{ColType, ScalarKind};

    #[test]
    fn ets_ordered_set_detaches_empty_partitions_and_bumps_epoch() {
        let schema = Arc::new(RowSchema::new(
            &[ColType::Fixed(ScalarKind::U64), ColType::Fixed(ScalarKind::U64)],
            0,
        ));
        let set = EtsOrderedSet::new(Arc::clone(&schema));
        // Insert 600 rows (> 2 * PARTITION_MAX = 512) to trigger multi-partition splits.
        for k in 0u64..600 {
            let row = RowPayload::build(&schema, &[k, k * 10], &[]).unwrap();
            assert!(set.insert(row));
        }
        assert!(set.has_split.load(AtomicOrdering::Acquire), "expected partition split");
        assert!(set.partitions.read().len() > 1);
        assert_eq!(set.len(), 600);

        // Populate thread-local walk cache via first() + next().
        let first = set.first().unwrap();
        assert_eq!(first.fixed_at(0), 0);
        let second = set.next(KeyRef::U64(0)).unwrap();
        assert_eq!(second.fixed_at(0), 1);
        let epoch_before = set.mutation_epoch.load(AtomicOrdering::Acquire);

        // delete_all_objects detaches non-root partitions, bumps epoch, and resets len/bytes.
        let removed = set.delete_all_objects();
        assert_eq!(removed, 600);
        assert_eq!(set.len(), 0);
        assert_eq!(set.approx_bytes(), 0);
        assert!(!set.has_split.load(AtomicOrdering::Acquire));
        assert_eq!(set.partitions.read().len(), 1);
        assert!(set.mutation_epoch.load(AtomicOrdering::Acquire) > epoch_before);
        assert!(set.first().is_none());

        // Re-inserting after clear works cleanly without stale partitions or cached entries.
        for k in [50u64, 10, 30] {
            let row = RowPayload::build(&schema, &[k, k + 1], &[]).unwrap();
            assert!(set.insert(row));
        }
        assert_eq!(set.len(), 3);
        let f = set.first().unwrap();
        assert_eq!(f.fixed_at(0), 10);
        let n1 = set.next(KeyRef::U64(10)).unwrap();
        assert_eq!(n1.fixed_at(0), 30);
        let n2 = set.next(KeyRef::U64(30)).unwrap();
        assert_eq!(n2.fixed_at(0), 50);
        assert!(set.next(KeyRef::U64(50)).is_none());

        // Incremental deletion: split again with 600 rows, then delete a contiguous range row-by-row
        // so at least one non-root partition becomes empty and is detached lazily.
        set.delete_all_objects();
        for k in 0u64..600 {
            let row = RowPayload::build(&schema, &[k, k * 2], &[]).unwrap();
            assert!(set.insert(row));
        }
        let parts_before = set.partitions.read().len();
        assert!(parts_before > 1);
        let epoch_read_before = set.mutation_epoch.load(AtomicOrdering::Acquire);
        assert_eq!(set.first().unwrap().fixed_at(0), 0);
        assert_eq!(set.last().unwrap().fixed_at(0), 599);
        assert_eq!(
            set.mutation_epoch.load(AtomicOrdering::Acquire),
            epoch_read_before,
            "read-only first/last must not bump mutation_epoch"
        );
        for k in 200u64..550 {
            assert!(set.delete(KeyRef::U64(k)));
        }
        assert!(
            set.partitions.read().len() < parts_before,
            "deleting a full partition's keys must lazily detach empty partitions (before={parts_before}, after={})",
            set.partitions.read().len()
        );
        assert_eq!(set.len(), 250);
        assert_eq!(set.first().unwrap().fixed_at(0), 0);
        assert_eq!(set.next(KeyRef::U64(199)).unwrap().fixed_at(0), 550);
        assert_eq!(set.last().unwrap().fixed_at(0), 599);
    }
}
