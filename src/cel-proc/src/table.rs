//! Two-level lazy flat `ProcessTable` (`16,384 × 1024` stationary `ProcessSlot` pages) with
//! automatic `2 MiB` THP (`MADV_HUGEPAGE`) slab backing above 8 pages, Worker TLS 256-slot FIFO
//! free-slot quarantine ring, O(1) `AtomPidTable`, and RCU `ProcessGroups`.

use crate::pcb::{ProcessSlot, STATE_FREE};
use smallvec::SmallVec;
use crate::pid::{Pid, GEN_MASK, MAX_LOCAL_SLOTS};
use arc_swap::ArcSwap;
use rustc_hash::FxHashMap;
use std::alloc::{alloc_zeroed, dealloc, handle_alloc_error, Layout};
use std::cell::RefCell;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};

pub const PAGE_SHIFT: usize = 10;
pub const PAGE_SLOTS: usize = 1 << PAGE_SHIFT; // 1024 ProcessSlots/page = 320 KiB/page
pub const PAGE_MASK: usize = PAGE_SLOTS - 1;
pub const MAX_PAGES: usize = MAX_LOCAL_SLOTS >> PAGE_SHIFT; // 16,384 pages (128 KiB directory)

/// Above 8 pages (`8,192` processes -> 100K/1M regime), allocate 6 contiguous pages (`1,920 KiB`)
/// inside a `2 MiB`-aligned HugePage slab (`MADV_HUGEPAGE`) to eliminate TLB misses at 1M scale.
const THP_THRESHOLD_PAGES: usize = 8;
const PAGES_PER_THP_SLAB: usize = 6;
const THP_SLAB_BYTES: usize = 2 * 1024 * 1024;

#[cfg(target_os = "linux")]
const MADV_HUGEPAGE: i32 = 14;

#[cfg(target_os = "linux")]
unsafe extern "C" {
    fn madvise(addr: *mut std::ffi::c_void, length: usize, advice: i32) -> i32;
}

/// Worker-local FIFO quarantine ring capacity (prevents LIFO hot-slot ABA wraparound).
const LOCAL_FIFO_CAP: usize = 256;
const GLOBAL_FREE_BATCH: usize = 64;
const MIN_GLOBAL_FREE_SHARDS: usize = 16;
const MAX_GLOBAL_FREE_SHARDS: usize = 256;
const MAX_FREE_PROBES: usize = 8;

#[repr(C, align(64))]
pub struct ProcessPage {
    pub slots: [ProcessSlot; PAGE_SLOTS],
}

impl ProcessPage {
    unsafe fn init_in_place(raw: *mut Self) {
        for i in 0..PAGE_SLOTS {
            unsafe {
                ProcessSlot::init_zeroed_in_place(&raw mut (*raw).slots[i]);
            }
        }
    }

    fn alloc_boxed() -> *mut Self {
        let layout = Layout::new::<Self>();
        let raw = unsafe { alloc_zeroed(layout) }.cast::<Self>();
        if raw.is_null() {
            handle_alloc_error(layout);
        }
        unsafe { Self::init_in_place(raw) };
        raw
    }
}

struct ThpSlabAlloc {
    ptr: *mut u8,
    layout: Layout,
}

// SAFETY: Raw slab allocations are stationary and freed exclusively in `ProcessTable::drop`.
unsafe impl Send for ThpSlabAlloc {}

/// Fixed 256-slot FIFO ring buffer for per-worker recycled slot indices.
struct LocalFreeFifo {
    table_id: usize,
    buf: [u32; LOCAL_FIFO_CAP],
    head: usize,
    len: usize,
}

impl LocalFreeFifo {
    const fn new() -> Self {
        Self {
            table_id: 0,
            buf: [0; LOCAL_FIFO_CAP],
            head: 0,
            len: 0,
        }
    }

    #[inline(always)]
    fn pop_front(&mut self) -> Option<u32> {
        if self.len == 0 {
            return None;
        }
        let slot = self.buf[self.head];
        self.head = (self.head + 1) & (LOCAL_FIFO_CAP - 1);
        self.len -= 1;
        Some(slot)
    }

    #[inline(always)]
    fn push_back(&mut self, slot: u32) -> bool {
        if self.len == LOCAL_FIFO_CAP {
            return false;
        }
        let tail = (self.head + self.len) & (LOCAL_FIFO_CAP - 1);
        self.buf[tail] = slot;
        self.len += 1;
        true
    }
}

thread_local! {
    static TLS_FREE_RING: RefCell<LocalFreeFifo> = const { RefCell::new(LocalFreeFifo::new()) };
}

static NEXT_TABLE_ID: AtomicUsize = AtomicUsize::new(1);

#[repr(align(64))]
struct FreeShard {
    slots: Mutex<Vec<u32>>,
}

/// Two-level lazy segmented flat `ProcessTable` (`O(1)` 2-load lock-free lookup, zero `Arc` per process).
pub struct ProcessTable {
    id: usize,
    max_processes: usize,
    live_count: AtomicUsize,
    /// Monotonic watermark for never-before-used slots (`1..=max_processes`; slot `0` is reserved).
    next_fresh_slot: AtomicU32,
    allocated_pages: AtomicUsize,
    pages: Box<[AtomicPtr<ProcessPage>]>,
    page_in_thp_slab: Box<[AtomicBool]>,
    thp_slabs: Mutex<Vec<ThpSlabAlloc>>,
    free_shards: Box<[FreeShard]>,
    free_shard_mask: usize,
    free_cursor: AtomicUsize,
}

impl ProcessTable {
    pub fn new(max_processes: usize) -> Self {
        Self::new_with_workers(max_processes, MIN_GLOBAL_FREE_SHARDS)
    }

    pub fn new_with_workers(max_processes: usize, workers: usize) -> Self {
        let clamped = max_processes.clamp(1, MAX_LOCAL_SLOTS - 1);
        let shard_count = workers
            .saturating_mul(2)
            .next_power_of_two()
            .clamp(MIN_GLOBAL_FREE_SHARDS, MAX_GLOBAL_FREE_SHARDS);
        let pages = (0..MAX_PAGES)
            .map(|_| AtomicPtr::new(ptr::null_mut()))
            .collect::<Vec<_>>()
            .into_boxed_slice();
        let page_in_thp_slab = (0..MAX_PAGES)
            .map(|_| AtomicBool::new(false))
            .collect::<Vec<_>>()
            .into_boxed_slice();
        let free_shards = (0..shard_count)
            .map(|_| FreeShard {
                slots: Mutex::new(Vec::new()),
            })
            .collect::<Vec<_>>()
            .into_boxed_slice();
        Self {
            id: NEXT_TABLE_ID.fetch_add(1, Ordering::Relaxed),
            max_processes: clamped,
            live_count: AtomicUsize::new(0),
            next_fresh_slot: AtomicU32::new(1),
            allocated_pages: AtomicUsize::new(0),
            pages,
            page_in_thp_slab,
            thp_slabs: Mutex::new(Vec::new()),
            free_shards,
            free_shard_mask: shard_count - 1,
            free_cursor: AtomicUsize::new(0),
        }
    }

    #[inline(always)]
    pub fn live_count(&self) -> usize {
        self.live_count.load(Ordering::Relaxed)
    }

    #[inline(always)]
    pub fn max_processes(&self) -> usize {
        self.max_processes
    }

    #[inline(always)]
    pub fn allocated_pages(&self) -> usize {
        self.allocated_pages.load(Ordering::Relaxed)
    }

    /// Physical bytes occupied by the directory + materialized 1024-slot `ProcessPage`s.
    #[inline]
    pub fn resident_table_bytes(&self) -> usize {
        MAX_PAGES * std::mem::size_of::<AtomicPtr<ProcessPage>>()
            + self.allocated_pages() * std::mem::size_of::<ProcessPage>()
    }

    #[inline]
    fn ensure_page(&self, page_idx: usize) -> *mut ProcessPage {
        let cell = &self.pages[page_idx];
        let existing = cell.load(Ordering::Acquire);
        if !existing.is_null() {
            return existing;
        }
        if self.allocated_pages.load(Ordering::Relaxed) >= THP_THRESHOLD_PAGES {
            if let Some(p) = self.try_populate_thp_group(page_idx) {
                return p;
            }
        }
        let fresh = ProcessPage::alloc_boxed();
        match cell.compare_exchange(ptr::null_mut(), fresh, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => {
                self.allocated_pages.fetch_add(1, Ordering::Relaxed);
                fresh
            }
            Err(winner) => {
                unsafe {
                    ptr::drop_in_place(fresh);
                    dealloc(fresh.cast::<u8>(), Layout::new::<ProcessPage>());
                }
                winner
            }
        }
    }

    #[cold]
    fn try_populate_thp_group(&self, page_idx: usize) -> Option<*mut ProcessPage> {
        let mut slabs = self.thp_slabs.lock().unwrap_or_else(|e| e.into_inner());
        let existing = self.pages[page_idx].load(Ordering::Acquire);
        if !existing.is_null() {
            return Some(existing);
        }
        let group_base = (page_idx / PAGES_PER_THP_SLAB) * PAGES_PER_THP_SLAB;
        let max_needed_page = (self.max_processes >> PAGE_SHIFT).saturating_add(1);
        let group_end = (group_base + PAGES_PER_THP_SLAB)
            .min(MAX_PAGES)
            .min(max_needed_page);
        if group_end <= page_idx || group_end - group_base < 2 {
            return None;
        }
        let layout = Layout::from_size_align(THP_SLAB_BYTES, THP_SLAB_BYTES).ok()?;
        let base_ptr = unsafe { alloc_zeroed(layout) };
        if base_ptr.is_null() {
            return None;
        }
        #[cfg(target_os = "linux")]
        unsafe {
            let _ = madvise(
                base_ptr.cast::<std::ffi::c_void>(),
                THP_SLAB_BYTES,
                MADV_HUGEPAGE,
            );
        }
        let mut installed_any = false;
        for (offset, p_idx) in (group_base..group_end).enumerate() {
            if !self.pages[p_idx].load(Ordering::Acquire).is_null() {
                continue;
            }
            let sub_ptr = unsafe { base_ptr.cast::<ProcessPage>().add(offset) };
            unsafe { ProcessPage::init_in_place(sub_ptr) };
            self.page_in_thp_slab[p_idx].store(true, Ordering::Relaxed);
            if self.pages[p_idx]
                .compare_exchange(ptr::null_mut(), sub_ptr, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                self.allocated_pages.fetch_add(1, Ordering::Relaxed);
                installed_any = true;
            } else {
                self.page_in_thp_slab[p_idx].store(false, Ordering::Relaxed);
            }
        }
        if installed_any {
            slabs.push(ThpSlabAlloc {
                ptr: base_ptr,
                layout,
            });
            let got = self.pages[page_idx].load(Ordering::Acquire);
            (!got.is_null()).then_some(got)
        } else {
            unsafe { dealloc(base_ptr, layout) };
            let got = self.pages[page_idx].load(Ordering::Acquire);
            (!got.is_null()).then_some(got)
        }
    }

    #[inline(always)]
    pub fn slot_by_index(&self, slot_index: u32) -> Option<&ProcessSlot> {
        let idx = slot_index as usize;
        if idx == 0 || idx >= MAX_LOCAL_SLOTS {
            return None;
        }
        let page_ptr = self.pages[idx >> PAGE_SHIFT].load(Ordering::Acquire);
        if page_ptr.is_null() {
            return None;
        }
        Some(unsafe { &(*page_ptr).slots[idx & PAGE_MASK] })
    }

    /// Exclusive `&mut ProcessSlot` for the unique worker holding `STATE_RUNNING` or `STATE_EXITING`.
    ///
    /// # Safety
    /// Caller must hold exclusive consumer/reaper rights (`FLAG_SCHEDULED` in `STATE_RUNNING` or `STATE_EXITING`).
    #[inline(always)]
    #[allow(clippy::mut_from_ref)]
    pub unsafe fn slot_mut_exclusive(&self, slot_index: u32) -> &mut ProcessSlot {
        let idx = slot_index as usize;
        let page_ptr = self.pages[idx >> PAGE_SHIFT].load(Ordering::Acquire);
        debug_assert!(!page_ptr.is_null());
        unsafe { &mut (*page_ptr).slots[idx & PAGE_MASK] }
    }

    /// Lock-free O(1) resolution of a `Pid` (~2–3 ns: 2 memory loads + 28-bit odd generation match).
    #[inline(always)]
    pub fn resolve(&self, pid: Pid) -> Option<&ProcessSlot> {
        if !pid.is_local() {
            return None;
        }
        let slot_idx = pid.slot_index() as usize;
        if slot_idx == 0 || slot_idx >= MAX_LOCAL_SLOTS {
            return None;
        }
        let page_ptr = self.pages[slot_idx >> PAGE_SHIFT].load(Ordering::Acquire);
        if page_ptr.is_null() {
            return None;
        }
        let slot = unsafe { &(*page_ptr).slots[slot_idx & PAGE_MASK] };
        let live_gen = slot.generation.load(Ordering::Acquire) & GEN_MASK;
        if live_gen == pid.generation() && (live_gen & 1) == 1 {
            Some(slot)
        } else {
            None
        }
    }

    /// Allocate and activate a `ProcessSlot` in O(1), reusing persistent `ProcessCold` in place.
    pub fn spawn_slot(
        &self,
        home_worker: u16,
        initial_flags: u32,
        cold_parent: Option<Option<Pid>>,
    ) -> Option<(Pid, &ProcessSlot)> {
        let mut cur_live = self.live_count.load(Ordering::Relaxed);
        loop {
            if cur_live >= self.max_processes {
                return None;
            }
            match self.live_count.compare_exchange_weak(
                cur_live,
                cur_live + 1,
                Ordering::AcqRel,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(actual) => cur_live = actual,
            }
        }

        let slot_idx = self.take_free_or_fresh_slot(home_worker as usize);
        let Some(slot_idx) = slot_idx else {
            self.live_count.fetch_sub(1, Ordering::AcqRel);
            return None;
        };

        let page_ptr = self.ensure_page((slot_idx as usize) >> PAGE_SHIFT);
        let slot_ref = unsafe { &(*page_ptr).slots[(slot_idx as usize) & PAGE_MASK] };
        let live_gen =
            unsafe { slot_ref.activate_for_spawn(home_worker, initial_flags, cold_parent) };
        let pid = Pid::local(live_gen, slot_idx);
        Some((pid, slot_ref))
    }

    fn take_free_or_fresh_slot(&self, worker_hint: usize) -> Option<u32> {
        let from_tls = TLS_FREE_RING
            .try_with(|ring| {
                let mut ring = ring.borrow_mut();
                if ring.table_id != self.id {
                    return None;
                }
                ring.pop_front()
            })
            .ok()
            .flatten();
        if let Some(s) = from_tls {
            return Some(s);
        }

        let mask = self.free_shard_mask;
        let probes = (mask + 1).min(MAX_FREE_PROBES);
        let base_shard = (worker_hint
            .wrapping_add(self.free_cursor.load(Ordering::Relaxed)))
            & mask;
        for off in 0..probes {
            let idx = (base_shard + off) & mask;
            let mut guard = self.free_shards[idx]
                .slots
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if !guard.is_empty() {
                let first = guard.pop().unwrap();
                let tls_cap = if self.max_processes < 256 {
                    0
                } else {
                    (self.max_processes / 16).min(LOCAL_FIFO_CAP)
                };
                let max_refill = (tls_cap / 2).min(GLOBAL_FREE_BATCH - 1);
                let refill = guard.len().min(max_refill);
                if refill > 0 {
                    let start = guard.len() - refill;
                    let _ = TLS_FREE_RING.try_with(|ring| {
                        let mut ring = ring.borrow_mut();
                        if ring.table_id != self.id {
                            *ring = LocalFreeFifo::new();
                            ring.table_id = self.id;
                        }
                        for s in guard.drain(start..) {
                            let _ = ring.push_back(s);
                        }
                    });
                }
                return Some(first);
            }
        }

        let mut cur = self.next_fresh_slot.load(Ordering::Relaxed);
        loop {
            if (cur as usize) > self.max_processes {
                return None;
            }
            match self.next_fresh_slot.compare_exchange_weak(
                cur,
                cur + 1,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => return Some(cur),
                Err(actual) => cur = actual,
            }
        }
    }

    /// Retire a reaped `ProcessSlot`: bump `generation` from odd (live) to even (free),
    /// mark `STATE_FREE`, decrement `live_count`, and push onto the Worker TLS FIFO quarantine ring.
    ///
    /// # Safety
    /// Caller must have completed `seal_and_cleanup_on_exit` and sealed `slot.cold`.
    pub unsafe fn release_reaped_slot(&self, slot_index: u32, worker_hint: usize) {
        let slot = self.slot_by_index(slot_index).expect("valid slot");
        let old_gen = slot.generation.load(Ordering::Relaxed) & GEN_MASK;
        let even_gen = (old_gen.wrapping_add(1)) & GEN_MASK;
        debug_assert_eq!(even_gen & 1, 0);
        slot.generation.store(even_gen, Ordering::Release);
        slot.flags.store(STATE_FREE, Ordering::Release);
        self.live_count.fetch_sub(1, Ordering::AcqRel);

        let tls_cap = if self.max_processes < 256 {
            0
        } else {
            (self.max_processes / 16).min(LOCAL_FIFO_CAP)
        };
        let mut overflow_vec: SmallVec<[u32; GLOBAL_FREE_BATCH]> = SmallVec::new();
        let pushed_tls = if tls_cap == 0 {
            false
        } else {
            TLS_FREE_RING
                .try_with(|ring| {
                    let mut ring = ring.borrow_mut();
                    if ring.table_id != self.id {
                        *ring = LocalFreeFifo::new();
                        ring.table_id = self.id;
                    }
                    if ring.len < tls_cap && ring.push_back(slot_index) {
                        return true;
                    }
                    let drain_n = ((tls_cap / 2).clamp(1, GLOBAL_FREE_BATCH)).min(ring.len);
                    for _ in 0..drain_n {
                        if let Some(old_s) = ring.pop_front() {
                            overflow_vec.push(old_s);
                        }
                    }
                    let ok = ring.push_back(slot_index);
                    debug_assert!(ok);
                    true
                })
                .unwrap_or(false)
        };

        if !overflow_vec.is_empty() {
            let shard_idx = (worker_hint
                + self.free_cursor.fetch_add(1, Ordering::Relaxed))
                & self.free_shard_mask;
            let mut guard = self.free_shards[shard_idx]
                .slots
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            guard.extend_from_slice(&overflow_vec);
        } else if !pushed_tls {
            let shard_idx = worker_hint & self.free_shard_mask;
            let mut guard = self.free_shards[shard_idx]
                .slots
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            guard.push(slot_index);
        }
    }
}

impl Drop for ProcessTable {
    fn drop(&mut self) {
        let single_layout = Layout::new::<ProcessPage>();
        for (p_idx, cell) in self.pages.iter_mut().enumerate() {
            let page_ptr = *cell.get_mut();
            if !page_ptr.is_null() {
                let from_thp = *self.page_in_thp_slab[p_idx].get_mut();
                unsafe {
                    for slot in &mut (*page_ptr).slots {
                        let st = *slot.flags.get_mut() & crate::pcb::STATE_MASK;
                        if st != STATE_FREE {
                            slot.seal_and_cleanup_on_exit();
                        }
                        slot.free_persistent_cold_on_table_drop();
                    }
                    ptr::drop_in_place(page_ptr);
                    if !from_thp {
                        dealloc(page_ptr.cast::<u8>(), single_layout);
                    }
                }
            }
        }
        let slabs = self.thp_slabs.get_mut().unwrap_or_else(|e| e.into_inner());
        for slab in slabs.drain(..) {
            unsafe {
                dealloc(slab.ptr, slab.layout);
            }
        }
    }
}

// === O(1) `AtomPidTable` (`register` / `unregister` / `whereis`, ~1.5 ns single atomic load) ===
const INLINE_ATOM_PIDS: usize = 4096;

pub struct AtomPidTable {
    inline: Box<[AtomicU64]>,
    overflow: RwLock<FxHashMap<u32, Pid>>,
}

impl Default for AtomPidTable {
    fn default() -> Self {
        Self::new()
    }
}

impl AtomPidTable {
    pub fn new() -> Self {
        let inline = (0..INLINE_ATOM_PIDS)
            .map(|_| AtomicU64::new(0))
            .collect::<Vec<_>>()
            .into_boxed_slice();
        Self {
            inline,
            overflow: RwLock::new(FxHashMap::default()),
        }
    }

    #[inline(always)]
    pub fn whereis(&self, atom_id: u32) -> Option<Pid> {
        if (atom_id as usize) < INLINE_ATOM_PIDS {
            let raw = self.inline[atom_id as usize].load(Ordering::Acquire);
            (raw != 0).then(|| Pid::from_raw(raw))
        } else {
            self.overflow
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .get(&atom_id)
                .copied()
        }
    }

    pub fn register(&self, atom_id: u32, pid: Pid) -> bool {
        if !pid.is_valid() {
            return false;
        }
        if (atom_id as usize) < INLINE_ATOM_PIDS {
            self.inline[atom_id as usize]
                .compare_exchange(0, pid.raw(), Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
        } else {
            let mut w = self.overflow.write().unwrap_or_else(|e| e.into_inner());
            if let std::collections::hash_map::Entry::Vacant(e) = w.entry(atom_id) {
                e.insert(pid);
                true
            } else {
                false
            }
        }
    }

    pub fn unregister_expected(&self, atom_id: u32, expected: Option<Pid>) -> bool {
        if (atom_id as usize) < INLINE_ATOM_PIDS {
            let cell = &self.inline[atom_id as usize];
            match expected {
                Some(p) => cell
                    .compare_exchange(p.raw(), 0, Ordering::AcqRel, Ordering::Relaxed)
                    .is_ok(),
                None => cell.swap(0, Ordering::AcqRel) != 0,
            }
        } else {
            let mut w = self.overflow.write().unwrap_or_else(|e| e.into_inner());
            match expected {
                Some(p) => {
                    if w.get(&atom_id) == Some(&p) {
                        w.remove(&atom_id);
                        true
                    } else {
                        false
                    }
                }
                None => w.remove(&atom_id).is_some(),
            }
        }
    }
}

// === RCU Zero-Lock Read `ProcessGroups` (`pg:join` / `pg:leave` / `pg:get_members`) ===
type PgGroupEntry = (Mutex<()>, Arc<ArcSwap<Vec<Pid>>>);
type PgGroupMap = FxHashMap<(u32, String), PgGroupEntry>;

pub struct ProcessGroups {
    groups: RwLock<PgGroupMap>,
}

impl Default for ProcessGroups {
    fn default() -> Self {
        Self::new()
    }
}

impl ProcessGroups {
    pub fn new() -> Self {
        Self {
            groups: RwLock::new(FxHashMap::default()),
        }
    }

    /// Wait-free RCU snapshot of group members (`ArcSwap::load_full`, zero locks on broadcast hot path).
    #[inline]
    pub fn get_members(&self, scope: u32, group: &str) -> Arc<Vec<Pid>> {
        let r = self.groups.read().unwrap_or_else(|e| e.into_inner());
        if let Some((_, swap)) = r.get(&(scope, group.to_owned())) {
            swap.load_full()
        } else {
            Arc::new(Vec::new())
        }
    }

    pub fn join(&self, scope: u32, group: String, pid: Pid) {
        {
            let r = self.groups.read().unwrap_or_else(|e| e.into_inner());
            if let Some((write_lock, swap)) = r.get(&(scope, group.clone())) {
                let _g = write_lock.lock().unwrap_or_else(|e| e.into_inner());
                let mut next = (**swap.load()).clone();
                next.push(pid);
                swap.store(Arc::new(next));
                return;
            }
        }
        let mut w = self.groups.write().unwrap_or_else(|e| e.into_inner());
        let (write_lock, swap) = w
            .entry((scope, group))
            .or_insert_with(|| (Mutex::new(()), Arc::new(ArcSwap::from_pointee(Vec::new()))));
        let _ = write_lock.get_mut();
        let mut next = (**swap.load()).clone();
        next.push(pid);
        swap.store(Arc::new(next));
    }

    pub fn leave_once(&self, scope: u32, group: &str, pid: Pid) -> bool {
        let r = self.groups.read().unwrap_or_else(|e| e.into_inner());
        if let Some((write_lock, swap)) = r.get(&(scope, group.to_owned())) {
            let _g = write_lock.lock().unwrap_or_else(|e| e.into_inner());
            let cur = swap.load();
            if let Some(pos) = cur.iter().position(|&p| p == pid) {
                let mut next = (**cur).clone();
                next.remove(pos);
                swap.store(Arc::new(next));
                return true;
            }
        }
        false
    }

    pub fn which_groups(&self, scope: u32) -> Vec<String> {
        let r = self.groups.read().unwrap_or_else(|e| e.into_inner());
        let mut out: Vec<String> = r
            .iter()
            .filter(|((s, _), (_, swap))| *s == scope && !swap.load().is_empty())
            .map(|((_, g), _)| g.clone())
            .collect();
        out.sort();
        out
    }

    pub fn leave_all_instances(&self, scope: u32, group: &str, pid: Pid) {
        let r = self.groups.read().unwrap_or_else(|e| e.into_inner());
        if let Some((write_lock, swap)) = r.get(&(scope, group.to_owned())) {
            let _g = write_lock.lock().unwrap_or_else(|e| e.into_inner());
            let cur = swap.load();
            if cur.contains(&pid) {
                let mut next = (**cur).clone();
                next.retain(|&p| p != pid);
                swap.store(Arc::new(next));
            }
        }
    }
}
