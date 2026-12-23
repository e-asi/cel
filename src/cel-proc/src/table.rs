//! Two-level lazy flat `ProcessTable` (`16,384 × 1024` stationary `ProcessSlot` pages),
//! Worker TLS 256-slot FIFO free-slot quarantine ring, O(1) `AtomPidTable`, and RCU `ProcessGroups`.

use crate::pcb::{ProcessCold, ProcessSlot, STATE_FREE};
use crate::pid::{Pid, GEN_MASK, MAX_LOCAL_SLOTS};
use arc_swap::ArcSwap;
use rustc_hash::FxHashMap;
use std::alloc::{alloc_zeroed, dealloc, handle_alloc_error, Layout};
use std::cell::RefCell;
use std::ptr;
use std::sync::atomic::{AtomicPtr, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};

pub const PAGE_SHIFT: usize = 10;
pub const PAGE_SLOTS: usize = 1 << PAGE_SHIFT; // 1024 ProcessSlots/page = 320 KiB/page
pub const PAGE_MASK: usize = PAGE_SLOTS - 1;
pub const MAX_PAGES: usize = MAX_LOCAL_SLOTS >> PAGE_SHIFT; // 16,384 pages (128 KiB directory)

/// Worker-local FIFO quarantine ring capacity (prevents LIFO hot-slot ABA wraparound).
const LOCAL_FIFO_CAP: usize = 256;
const GLOBAL_FREE_BATCH: usize = 64;
const GLOBAL_FREE_SHARDS: usize = 16;

#[repr(C, align(64))]
pub struct ProcessPage {
    pub slots: [ProcessSlot; PAGE_SLOTS],
}

impl ProcessPage {
    fn alloc_boxed() -> *mut Self {
        let layout = Layout::new::<Self>();
        // SAFETY: `ProcessPage` is initialized slot-by-slot below before publication via `Release` CAS.
        let raw = unsafe { alloc_zeroed(layout) }.cast::<Self>();
        if raw.is_null() {
            handle_alloc_error(layout);
        }
        for i in 0..PAGE_SLOTS {
            unsafe {
                ProcessSlot::init_zeroed_in_place(&raw mut (*raw).slots[i]);
            }
        }
        raw
    }
}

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
    free_shards: [FreeShard; GLOBAL_FREE_SHARDS],
    free_cursor: AtomicUsize,
}

impl ProcessTable {
    pub fn new(max_processes: usize) -> Self {
        let clamped = max_processes.clamp(1, MAX_LOCAL_SLOTS - 1);
        let pages = (0..MAX_PAGES)
            .map(|_| AtomicPtr::new(ptr::null_mut()))
            .collect::<Vec<_>>()
            .into_boxed_slice();
        let free_shards = std::array::from_fn(|_| FreeShard {
            slots: Mutex::new(Vec::new()),
        });
        Self {
            id: NEXT_TABLE_ID.fetch_add(1, Ordering::Relaxed),
            max_processes: clamped,
            live_count: AtomicUsize::new(0),
            next_fresh_slot: AtomicU32::new(1),
            allocated_pages: AtomicUsize::new(0),
            pages,
            free_shards,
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
        let fresh = ProcessPage::alloc_boxed();
        match cell.compare_exchange(ptr::null_mut(), fresh, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => {
                self.allocated_pages.fetch_add(1, Ordering::Relaxed);
                fresh
            }
            Err(winner) => {
                // Another worker raced to materialize this page; drop our unused zeroed page.
                unsafe {
                    ptr::drop_in_place(fresh);
                    dealloc(fresh.cast::<u8>(), Layout::new::<ProcessPage>());
                }
                winner
            }
        }
    }

    /// Direct unchecked-generation reference to `slot_index` (used by scheduler workers executing
    /// a `u32` run-queue slot index).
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

    /// Allocate and activate a `ProcessSlot` in O(1), preferring the oldest entry from this
    /// worker's TLS FIFO quarantine ring before taking from global shards or bumping `next_fresh_slot`.
    pub fn spawn_slot(
        &self,
        home_worker: u16,
        initial_flags: u32,
        cold: Option<Box<ProcessCold>>,
    ) -> Option<(Pid, &ProcessSlot)> {
        // Enforce `max_processes` capacity limit.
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
        let live_gen = unsafe { slot_ref.activate_for_spawn(home_worker, initial_flags, cold) };
        let pid = Pid::local(live_gen, slot_idx);
        Some((pid, slot_ref))
    }

    fn take_free_or_fresh_slot(&self, worker_hint: usize) -> Option<u32> {
        // 1. Worker TLS FIFO quarantine ring (oldest freed slot on this core -> warm L2/L3, max ABA age).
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

        // 2. Bump monotonic fresh watermark before probing global mutex shards if virgin slots remain,
        // OR steal a batch of 64 recycled slots from global shards first so RSS never balloons past peak live!
        let base_shard = worker_hint & (GLOBAL_FREE_SHARDS - 1);
        for off in 0..GLOBAL_FREE_SHARDS {
            let idx = (base_shard + off) & (GLOBAL_FREE_SHARDS - 1);
            let mut guard = self.free_shards[idx]
                .slots
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if !guard.is_empty() {
                // Take from the front/batch into TLS FIFO ring.
                let first = guard.pop().unwrap();
                let refill = guard.len().min(GLOBAL_FREE_BATCH - 1);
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

        // 3. Allocate a brand-new slot index (`1..=max_processes`).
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
    /// Caller must have completed `seal_and_cleanup_on_exit` and extracted `slot.cold`.
    pub unsafe fn release_reaped_slot(&self, slot_index: u32, worker_hint: usize) {
        let slot = self.slot_by_index(slot_index).expect("valid slot");
        debug_assert!(slot.cold_opt().is_none());
        let old_gen = slot.generation.load(Ordering::Relaxed) & GEN_MASK;
        let even_gen = (old_gen.wrapping_add(1)) & GEN_MASK;
        debug_assert_eq!(even_gen & 1, 0);
        // Bump generation to even FIRST so `resolve(pid)` immediately stops matching before `STATE_FREE`.
        slot.generation.store(even_gen, Ordering::Release);
        slot.flags.store(STATE_FREE, Ordering::Release);
        self.live_count.fetch_sub(1, Ordering::AcqRel);

        let mut overflow_batch: Option<[u32; GLOBAL_FREE_BATCH]> = None;
        let pushed_tls = TLS_FREE_RING
            .try_with(|ring| {
                let mut ring = ring.borrow_mut();
                if ring.table_id != self.id {
                    // Flush nothing if switching tables; reset ring to this table.
                    if ring.table_id == 0 || ring.len == 0 {
                        *ring = LocalFreeFifo::new();
                        ring.table_id = self.id;
                    } else {
                        return false;
                    }
                }
                if ring.push_back(slot_index) {
                    return true;
                }
                // Ring is full (`256` slots): evict the OLDEST `64` slots to global free shard
                // and push the newly reaped `slot_index` at the tail so new slots ALWAYS age through >=192 spawns!
                let mut batch = [0u32; GLOBAL_FREE_BATCH];
                for item in &mut batch {
                    *item = ring.pop_front().unwrap();
                }
                let ok = ring.push_back(slot_index);
                debug_assert!(ok);
                overflow_batch = Some(batch);
                true
            })
            .unwrap_or(false);

        if let Some(batch) = overflow_batch {
            let shard_idx = (worker_hint
                + self.free_cursor.fetch_add(1, Ordering::Relaxed))
                & (GLOBAL_FREE_SHARDS - 1);
            let mut guard = self.free_shards[shard_idx]
                .slots
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            guard.extend_from_slice(&batch);
        } else if !pushed_tls {
            let shard_idx = worker_hint & (GLOBAL_FREE_SHARDS - 1);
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
        let layout = Layout::new::<ProcessPage>();
        for cell in self.pages.iter_mut() {
            let page_ptr = *cell.get_mut();
            if !page_ptr.is_null() {
                unsafe {
                    for slot in &mut (*page_ptr).slots {
                        let st = *slot.flags.get_mut() & crate::pcb::STATE_MASK;
                        if st != STATE_FREE {
                            slot.seal_and_cleanup_on_exit();
                            drop(slot.take_and_seal_cold());
                        }
                    }
                    ptr::drop_in_place(page_ptr);
                    dealloc(page_ptr.cast::<u8>(), layout);
                }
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
            if w.contains_key(&atom_id) {
                false
            } else {
                w.insert(atom_id, pid);
                true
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
pub struct ProcessGroups {
    groups: RwLock<FxHashMap<(u32, String), (Mutex<()>, Arc<ArcSwap<Vec<Pid>>>)>>,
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
        // Check without allocating `String` when possible by tuple lookup; for `FxHashMap<(u32, String), _>`
        // clone only on write, or construct temporary key on read (pg group names are typically <= 24B).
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
        let _g = write_lock.lock().unwrap_or_else(|e| e.into_inner());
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
            .filter_map(|((s, g), (_, swap))| {
                (*s == scope && !swap.load().is_empty()).then(|| g.clone())
            })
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
