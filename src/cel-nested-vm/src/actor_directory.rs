//! Lock-free dynamic segmented Actor directory.
//! IDs remain opaque per-Owner monotonic identities; pages do not change wire
//! representation or allow an old ID to name a new Actor.
//!
//! Geometry:
//! - `PAGE_SIZE = 1024` slots per page (`PAGE_SHIFT = 10`)
//! - `GROUP_SIZE = 1024` pages per group (`GROUP_SHIFT = 10`, 1,048,576 IDs/group)
//! - `group0` is stored inline for IDs `[0, 1_048_576)` (2 lock-free loads, zero locks).
//! - `extra_groups` grows dynamically for IDs `>= 1_048_576` with zero hard ceiling.
//! - Each page tracks `retired: AtomicU32`; once `retired == PAGE_SIZE` (covering both
//!   normal exits and aborted spawns via `retire_unused`), the page is atomically detached
//!   via `ArcSwapOption::store(None)`. Fully retired extra groups are likewise detached.
use arc_swap::{ArcSwap, ArcSwapOption};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering},
};

pub(super) const PAGE_SHIFT: usize = 10;
pub(super) const PAGE_SIZE: usize = 1 << PAGE_SHIFT;
const PAGE_MASK: usize = PAGE_SIZE - 1;

const GROUP_SHIFT: usize = 10;
const GROUP_SIZE: usize = 1 << GROUP_SHIFT;
const GROUP_MASK: usize = GROUP_SIZE - 1;

struct Page<T> {
    slots: Box<[ArcSwapOption<T>]>,
    retired: AtomicU32,
}

impl<T> Page<T> {
    fn new(page_idx: u64) -> Self {
        let slots = (0..PAGE_SIZE)
            .map(|_| ArcSwapOption::empty())
            .collect::<Vec<_>>()
            .into_boxed_slice();
        // ID 0 is never issued (alloc_id starts at 1), so page 0 starts with 1 retired slot.
        let initial_retired = if page_idx == 0 { 1 } else { 0 };
        Self {
            slots,
            retired: AtomicU32::new(initial_retired),
        }
    }
}

struct Group<T> {
    pages: Box<[ArcSwapOption<Page<T>>]>,
    retired_pages: AtomicU32,
}

impl<T> Group<T> {
    fn new() -> Self {
        let pages = (0..GROUP_SIZE)
            .map(|_| ArcSwapOption::empty())
            .collect::<Vec<_>>()
            .into_boxed_slice();
        Self {
            pages,
            retired_pages: AtomicU32::new(0),
        }
    }
}

pub(super) struct Directory<T> {
    next_id: AtomicU64,
    count: AtomicUsize,
    group0: Group<T>,
    extra_groups: ArcSwap<Vec<Option<Arc<Group<T>>>>>,
    init_lock: Mutex<()>,
}

impl<T> Default for Directory<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T> Directory<T> {
    pub(super) fn new() -> Self {
        Self {
            next_id: AtomicU64::new(1),
            count: AtomicUsize::new(0),
            group0: Group::new(),
            extra_groups: ArcSwap::from_pointee(Vec::new()),
            init_lock: Mutex::new(()),
        }
    }

    pub(super) fn for_workers(_workers: usize) -> Self {
        Self::new()
    }

    /// Allocate a dense, strictly monotonic per-Owner Actor ID and ensure its
    /// page shell is installed before returning. Every issued ID MUST be
    /// accounted for exactly once via either `remove_returning(id)` (after
    /// successful insertion) or `retire_unused(id)` (if spawn aborts before
    /// insertion).
    pub(super) fn alloc_id(&self) -> Option<u64> {
        let id = self
            .next_id
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                (n < u64::MAX).then_some(n + 1)
            })
            .ok()?;
        self.ensure_page(id);
        Some(id)
    }

    #[inline]
    fn split_id(id: u64) -> Option<(usize, usize, usize, u64)> {
        let page_idx = id >> PAGE_SHIFT;
        let group_idx = usize::try_from(page_idx >> GROUP_SHIFT).ok()?;
        let page_in_group = (page_idx as usize) & GROUP_MASK;
        let slot_in_page = (id as usize) & PAGE_MASK;
        Some((group_idx, page_in_group, slot_in_page, page_idx))
    }

    #[inline]
    fn ensure_page(&self, id: u64) {
        let Some((group_idx, page_in_group, _, page_idx)) = Self::split_id(id) else {
            return;
        };
        // Fast path: 1023 out of 1024 spawns hit an already-initialized page without locking.
        if group_idx == 0 {
            if self.group0.pages[page_in_group].load().is_some() {
                return;
            }
        } else {
            let groups = self.extra_groups.load();
            if let Some(Some(group)) = groups.get(group_idx - 1) {
                if group.pages[page_in_group].load().is_some() {
                    return;
                }
            }
        }

        // Cold path: initialize page shell (1 in 1024) or grow extra_groups (1 in 1,048,576).
        let _guard = self.init_lock.lock().unwrap_or_else(|e| e.into_inner());
        if group_idx == 0 {
            if self.group0.pages[page_in_group].load().is_none() {
                self.group0.pages[page_in_group].store(Some(Arc::new(Page::new(page_idx))));
            }
            return;
        }
        let extra_idx = group_idx - 1;
        let group = {
            let current = self.extra_groups.load();
            if let Some(Some(existing)) = current.get(extra_idx) {
                Arc::clone(existing)
            } else {
                let mut next = (**current).clone();
                if next.len() <= extra_idx {
                    next.resize(extra_idx + 1, None);
                }
                let created = Arc::new(Group::new());
                next[extra_idx] = Some(Arc::clone(&created));
                self.extra_groups.store(Arc::new(next));
                created
            }
        };
        if group.pages[page_in_group].load().is_none() {
            group.pages[page_in_group].store(Some(Arc::new(Page::new(page_idx))));
        }
    }

    #[inline]
    fn with_page<R>(&self, id: u64, f: impl FnOnce(Option<(&Page<T>, usize)>) -> R) -> R {
        let Some((group_idx, page_in_group, slot_in_page, _)) = Self::split_id(id) else {
            return f(None);
        };
        if group_idx == 0 {
            let page = self.group0.pages[page_in_group].load();
            return match page.as_deref() {
                Some(p) => f(Some((p, slot_in_page))),
                None => f(None),
            };
        }
        let groups = self.extra_groups.load();
        let Some(Some(group)) = groups.get(group_idx - 1) else {
            return f(None);
        };
        let page = group.pages[page_in_group].load();
        match page.as_deref() {
            Some(p) => f(Some((p, slot_in_page))),
            None => f(None),
        }
    }

    fn detach_extra_group(&self, group_idx: usize) {
        let _guard = self.init_lock.lock().unwrap_or_else(|e| e.into_inner());
        let current = self.extra_groups.load();
        let extra_idx = group_idx - 1;
        if current.get(extra_idx).is_some_and(Option::is_some) {
            let mut next = (**current).clone();
            next[extra_idx] = None;
            self.extra_groups.store(Arc::new(next));
        }
    }

    #[inline]
    fn retire_page_slot(&self, id: u64, page: &Page<T>) {
        if page.retired.fetch_add(1, Ordering::AcqRel) + 1 != PAGE_SIZE as u32 {
            return;
        }
        let Some((group_idx, page_in_group, _, _)) = Self::split_id(id) else {
            return;
        };
        if group_idx == 0 {
            self.group0.pages[page_in_group].store(None);
            return;
        }
        let groups = self.extra_groups.load();
        if let Some(Some(group)) = groups.get(group_idx - 1) {
            group.pages[page_in_group].store(None);
            if group.retired_pages.fetch_add(1, Ordering::AcqRel) + 1 == GROUP_SIZE as u32 {
                self.detach_extra_group(group_idx);
            }
        }
    }

    /// Retire an ID allocated by `alloc_id` that was never inserted into the directory
    /// (e.g. spawn aborted with `Error::Closed` or `Error::Full`).
    pub(super) fn retire_unused(&self, id: u64) {
        self.with_page(id, |entry| {
            if let Some((page, _)) = entry {
                self.retire_page_slot(id, page);
            }
        });
    }

    #[inline]
    pub(super) fn len(&self) -> usize {
        self.count.load(Ordering::Acquire)
    }

    pub(super) fn try_insert_bounded(&self, id: u64, actor: Arc<T>, max: usize) -> bool {
        if self
            .count
            .try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                (n < max).then_some(n + 1)
            })
            .is_err()
        {
            return false;
        }
        self.ensure_page(id);
        let old = self.with_page(id, |entry| {
            let (page, slot) = entry.expect("actor directory page missing after ensure_page");
            page.slots[slot].swap(Some(actor))
        });
        if old.is_some() {
            self.count.fetch_sub(1, Ordering::AcqRel);
        }
        drop(old);
        true
    }

    pub(super) fn insert(&self, id: u64, actor: Arc<T>) {
        self.count.fetch_add(1, Ordering::AcqRel);
        self.ensure_page(id);
        let old = self.with_page(id, |entry| {
            let (page, slot) = entry.expect("actor directory page missing after ensure_page");
            page.slots[slot].swap(Some(actor))
        });
        if old.is_some() {
            self.count.fetch_sub(1, Ordering::AcqRel);
        }
        drop(old);
    }

    /// Lock-free O(1) check whether `expected` at `id` is the sole live entry
    /// in the directory (zero Vec allocation, zero 1024-slot page scan).
    #[inline]
    pub(super) fn matches_sole(&self, id: u64, expected: &Arc<T>) -> bool {
        if self.count.load(Ordering::Acquire) != 1 {
            return false;
        }
        let matches = self.with_page(id, |entry| match entry {
            Some((page, slot)) => {
                let guard = page.slots[slot].load();
                guard.as_ref().is_some_and(|arc| Arc::ptr_eq(arc, expected))
            }
            None => false,
        });
        matches && self.count.load(Ordering::Acquire) == 1
    }

    #[inline]
    pub(crate) fn with_slot<R>(&self, id: u64, f: impl FnOnce(Option<&T>) -> R) -> R {
        self.with_page(id, |entry| match entry {
            Some((page, slot)) => {
                let guard = page.slots[slot].load();
                f(guard.as_deref())
            }
            None => f(None),
        })
    }

    #[inline]
    pub(crate) fn get(&self, id: u64) -> Option<Arc<T>> {
        self.with_page(id, |entry| {
            let (page, slot) = entry?;
            let guard = page.slots[slot].load();
            guard.as_ref().map(Arc::clone)
        })
    }

    #[inline]
    pub(super) fn contains_key(&self, id: u64) -> bool {
        self.with_page(id, |entry| {
            entry.is_some_and(|(page, slot)| page.slots[slot].load().is_some())
        })
    }

    pub(super) fn remove_returning(&self, id: u64) -> Option<Arc<T>> {
        self.with_page(id, |entry| {
            let (page, slot) = entry?;
            let removed = page.slots[slot].swap(None)?;
            self.count.fetch_sub(1, Ordering::AcqRel);
            self.retire_page_slot(id, page);
            Some(removed)
        })
    }

    #[cfg(test)]
    pub(super) fn clear(&self) {
        drop(self.clear_returning());
    }

    pub(super) fn clear_returning(&self) -> Vec<Arc<T>> {
        let mut all = Vec::with_capacity(self.len());
        for page_slot in self.group0.pages.iter() {
            if let Some(page) = page_slot.swap(None) {
                for slot in page.slots.iter() {
                    if let Some(actor) = slot.swap(None) {
                        all.push(actor);
                    }
                }
            }
        }
        let old_extra = {
            let _guard = self.init_lock.lock().unwrap_or_else(|e| e.into_inner());
            self.extra_groups.swap(Arc::new(Vec::new()))
        };
        for group in old_extra.iter().flatten() {
            for page_slot in group.pages.iter() {
                if let Some(page) = page_slot.swap(None) {
                    for slot in page.slots.iter() {
                        if let Some(actor) = slot.swap(None) {
                            all.push(actor);
                        }
                    }
                }
            }
        }
        self.count.store(0, Ordering::Release);
        all
    }

    fn visit_group_values(group: &Group<T>, all: &mut Vec<Arc<T>>) {
        for page_slot in group.pages.iter() {
            let page_guard = page_slot.load();
            if let Some(page) = page_guard.as_deref() {
                for slot in page.slots.iter() {
                    let guard = slot.load();
                    if let Some(actor) = guard.as_ref() {
                        all.push(Arc::clone(actor));
                    }
                }
            }
        }
    }

    pub(super) fn snapshot_values(&self) -> Vec<Arc<T>> {
        let mut all = Vec::with_capacity(self.len());
        Self::visit_group_values(&self.group0, &mut all);
        let extra = self.extra_groups.load();
        for group in extra.iter().flatten() {
            Self::visit_group_values(group, &mut all);
        }
        all
    }

    fn visit_group_entries(
        group_idx: usize,
        group: &Group<T>,
        start_page: usize,
        start_slot: usize,
        limit: usize,
        all: &mut Vec<(u64, Arc<T>)>,
    ) -> bool {
        let group_base = (group_idx as u64) << (GROUP_SHIFT + PAGE_SHIFT);
        for page_in_group in start_page..GROUP_SIZE {
            let page_guard = group.pages[page_in_group].load();
            let Some(page) = page_guard.as_deref() else {
                continue;
            };
            let page_base = group_base | ((page_in_group as u64) << PAGE_SHIFT);
            let s_start = if page_in_group == start_page {
                start_slot
            } else {
                0
            };
            for slot_in_page in s_start..PAGE_SIZE {
                let guard = page.slots[slot_in_page].load();
                if let Some(actor) = guard.as_ref() {
                    all.push((page_base | (slot_in_page as u64), Arc::clone(actor)));
                    if all.len() >= limit {
                        return true;
                    }
                }
            }
        }
        false
    }

    pub(super) fn snapshot_entries_sorted(&self) -> Vec<(u64, Arc<T>)> {
        let mut all = Vec::with_capacity(self.len());
        Self::visit_group_entries(0, &self.group0, 0, 0, usize::MAX, &mut all);
        let extra = self.extra_groups.load();
        for (idx, group_opt) in extra.iter().enumerate() {
            if let Some(group) = group_opt {
                Self::visit_group_entries(idx + 1, group, 0, 0, usize::MAX, &mut all);
            }
        }
        all
    }

    pub(super) fn snapshot_page(&self, after: Option<u64>, limit: usize) -> Vec<(u64, Arc<T>)> {
        if limit == 0 {
            return Vec::new();
        }
        let start_id = match after {
            Some(u64::MAX) => return Vec::new(),
            Some(a) => a + 1,
            None => 0,
        };
        let Some((start_group, start_page, start_slot, _)) = Self::split_id(start_id) else {
            return Vec::new();
        };
        let mut all = Vec::with_capacity(limit.min(self.len()));
        if start_group == 0
            && Self::visit_group_entries(0, &self.group0, start_page, start_slot, limit, &mut all)
        {
            return all;
        }
        let extra = self.extra_groups.load();
        let extra_start = start_group.saturating_sub(1);
        for (offset, group_opt) in extra.iter().enumerate().skip(extra_start) {
            let Some(group) = group_opt else {
                continue;
            };
            let group_idx = offset + 1;
            let (p_start, s_start) = if group_idx == start_group {
                (start_page, start_slot)
            } else {
                (0, 0)
            };
            if Self::visit_group_entries(group_idx, group, p_start, s_start, limit, &mut all) {
                return all;
            }
        }
        all
    }

    #[cfg(test)]
    fn active_page_count(&self) -> usize {
        let mut n = self
            .group0
            .pages
            .iter()
            .filter(|p| p.load().is_some())
            .count();
        let extra = self.extra_groups.load();
        for group in extra.iter().flatten() {
            n += group.pages.iter().filter(|p| p.load().is_some()).count();
        }
        n
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dynamic_directory_reclaims_full_pages_and_rejects_stale_ids() {
        let directory = Directory::<u64>::default();
        // Issue 3 full pages + 100 entries on page 3 (total 3171 IDs: 1..=3171).
        let total = PAGE_SIZE * 3 + 100;
        let mut ids = Vec::with_capacity(total);
        for _ in 0..total {
            let id = directory.alloc_id().unwrap();
            assert!(directory.try_insert_bounded(id, Arc::new(id), total + 10));
            ids.push(id);
        }
        assert_eq!(directory.len(), total);
        assert_eq!(directory.active_page_count(), 4);

        // Remove all entries on pages 0, 1, 2 -> all 3 pages must be reclaimed, leaving only page 3.
        for &id in &ids[..(PAGE_SIZE * 3 - 1)] {
            assert_eq!(directory.remove_returning(id).as_deref(), Some(&id));
            assert!(directory.get(id).is_none());
            assert!(directory.with_slot(id, |slot| slot.is_none()));
        }
        assert_eq!(directory.active_page_count(), 1);
        assert_eq!(directory.len(), 101);

        // Remaining entries on page 3 are still intact and ordered.
        for &id in &ids[(PAGE_SIZE * 3 - 1)..] {
            assert_eq!(directory.get(id).as_deref(), Some(&id));
        }

        directory.clear();
        assert_eq!(directory.len(), 0);
        assert_eq!(directory.active_page_count(), 0);
    }

    #[test]
    fn dynamic_directory_reclaims_pages_with_aborted_spawns() {
        let directory = Directory::<u64>::default();
        // Mix inserted-and-removed IDs with aborted (retire_unused) IDs across page 0 and page 1.
        for i in 0..(PAGE_SIZE * 2 - 1) {
            let id = directory.alloc_id().unwrap();
            if i % 3 == 0 {
                directory.retire_unused(id);
            } else {
                directory.insert(id, Arc::new(id));
                assert_eq!(directory.remove_returning(id).as_deref(), Some(&id));
            }
        }
        assert_eq!(directory.len(), 0);
        assert_eq!(directory.active_page_count(), 0);
    }

    #[test]
    fn dynamic_directory_scales_past_262144_and_1m_group_boundary() {
        let directory = Directory::<u64>::default();
        // Jump next_id past old FAST_SLOTS (262,144) and across the 1,048,576 group0->group1 boundary.
        let boundary = (GROUP_SIZE * PAGE_SIZE) as u64;
        directory.next_id.store(boundary - 5, Ordering::Relaxed);
        let mut ids = Vec::new();
        for _ in 0..16 {
            let id = directory.alloc_id().unwrap();
            directory.insert(id, Arc::new(id));
            ids.push(id);
        }
        assert_eq!(directory.len(), 16);
        for &id in &ids {
            assert_eq!(directory.get(id).as_deref(), Some(&id));
            assert_eq!(directory.with_slot(id, |s| s.copied()), Some(id));
        }
        // Paginate across group0 -> group1 boundary without duplicates or omissions.
        let mut seen = Vec::new();
        let mut cursor = None;
        loop {
            let page = directory.snapshot_page(cursor, 5);
            if page.is_empty() {
                break;
            }
            for (id, val) in page {
                assert_eq!(id, *val);
                if let Some(prev) = seen.last() {
                    assert!(id > *prev);
                }
                seen.push(id);
                cursor = Some(id);
            }
        }
        assert_eq!(seen, ids);
    }

    #[test]
    fn dynamic_directory_concurrent_insert_remove_reclaim_and_paginate() {
        let directory = Arc::new(Directory::<u64>::default());
        // Insert a long-lived anchor on page 0.
        let anchor = directory.alloc_id().unwrap();
        directory.insert(anchor, Arc::new(anchor));

        std::thread::scope(|scope| {
            // 4 writer threads churning IDs across multiple pages (including aborted spawns).
            for t in 0..4u64 {
                let dir = Arc::clone(&directory);
                scope.spawn(move || {
                    for i in 0..4_000u64 {
                        let id = dir.alloc_id().unwrap();
                        if (i + t) % 7 == 0 {
                            dir.retire_unused(id);
                            assert!(dir.get(id).is_none());
                        } else {
                            dir.insert(id, Arc::new(id));
                            assert_eq!(dir.with_slot(id, |v| v.copied()), Some(id));
                            assert_eq!(dir.remove_returning(id).as_deref(), Some(&id));
                            assert!(dir.get(id).is_none());
                        }
                    }
                });
            }
            // 2 reader threads verifying anchor visibility + strictly monotonic pagination.
            for _ in 0..2 {
                let dir = Arc::clone(&directory);
                scope.spawn(move || {
                    for _ in 0..500 {
                        assert_eq!(dir.with_slot(anchor, |v| v.copied()), Some(anchor));
                        let mut cursor = None;
                        let mut prev = 0u64;
                        let mut saw_anchor = false;
                        for _ in 0..16 {
                            let page = dir.snapshot_page(cursor, 32);
                            if page.is_empty() {
                                break;
                            }
                            for (id, val) in page {
                                assert_eq!(id, *val);
                                assert!(id > prev, "pagination must be strictly ascending");
                                if id == anchor {
                                    saw_anchor = true;
                                }
                                prev = id;
                                cursor = Some(id);
                            }
                        }
                        assert!(saw_anchor, "live anchor must never be missed in pagination");
                    }
                });
            }
        });

        assert_eq!(directory.len(), 1);
        assert_eq!(directory.get(anchor).as_deref(), Some(&anchor));
        // Only page 0 (holding anchor) and at most the tail page should remain active.
        assert!(
            directory.active_page_count() <= 2,
            "expected retired intermediate pages to be reclaimed, active={}",
            directory.active_page_count()
        );
    }

    #[test]
    fn dynamic_directory_1m_cumulative_spawns_reclaims_all_retired_pages() {
        let directory = Directory::<u64>::default();
        // Exceed 1,048,576 cumulative IDs (full group0 + into group1) while keeping <= 1 live actor.
        let total = GROUP_SIZE * PAGE_SIZE + PAGE_SIZE * 2 + 17;
        let payload = Arc::new(42u64);
        for _ in 0..total {
            let id = directory.alloc_id().unwrap();
            assert!(directory.try_insert_bounded(id, Arc::clone(&payload), 16));
            assert!(directory.with_slot(id, |v| v == Some(&42)));
            assert!(directory.remove_returning(id).is_some());
        }
        assert_eq!(directory.len(), 0);
        // Only the partially filled tail page in group1 remains active; all 1026 prior pages were reclaimed.
        assert_eq!(directory.active_page_count(), 1);
    }
}
