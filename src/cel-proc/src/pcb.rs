//! 320-byte cache-line isolated `ProcessSlot` (PCB) with strict `UnsafeCell` aliasing soundness,
//! 80-byte `MsgNode` carrying `target_gen` + `byte_len_kib` with TLS + batch-swap lock-free node
//! recycling, embedded Vyukov `mailbox_stub`, 4-state `call_epoch` (`[caller_gen:28 | seq:34 | st:2]`)
//! fast reply slot, full 64-bit `TimerHandle`, 2-slot `recv_marks` ring, static `DropMap`, and
//! slot-persistent `ProcessCold` lifecycle extension (zero UAF on concurrent reap).

use crate::envelope::Envelope;
use crate::pid::{ExitReason, Pid, GEN_MASK};
use smallvec::SmallVec;
use std::cell::{RefCell, UnsafeCell};
use std::mem::{align_of, needs_drop, offset_of, size_of, ManuallyDrop, MaybeUninit};
use std::ops::{Deref, DerefMut};
use std::ptr;
use std::sync::atomic::{AtomicPtr, AtomicU16, AtomicU32, AtomicU64, AtomicU8, Ordering};

// === `ProcessSlot.flags` layout ===
pub const STATE_MASK: u32 = 0b111;
pub const STATE_FREE: u32 = 0;
pub const STATE_WAITING: u32 = 1;
pub const STATE_RUNNABLE: u32 = 2;
pub const STATE_RUNNING: u32 = 3;
pub const STATE_EXITING: u32 = 4;

pub const FLAG_TRAP_EXIT: u32 = 1 << 3;
pub const FLAG_KILLED: u32 = 1 << 4;
pub const FLAG_EXITING: u32 = 1 << 5;
pub const FLAG_SYS_PRIO: u32 = 1 << 6;
/// Exclusive scheduling/reaping token (`0 -> 1` grants unique right to enqueue into `runq`).
pub const FLAG_SCHEDULED: u32 = 1 << 7;
/// Linearizable producer wakeup barrier preventing lost wakeups during `RUNNING -> WAITING`.
pub const FLAG_NOTIFIED: u32 = 1 << 8;
/// Set by `recv_wheel` when waking a `Waiting` process due to `receive ... after` expiry.
pub const FLAG_TIMEOUT_FIRED: u32 = 1 << 9;
/// Consumer-side flag tracking whether `mailbox_stub` is currently linked in the MPSC chain.
pub const FLAG_STUB_LINKED: u32 = 1 << 10;
/// Marks a `behaviour(gen_server)` process (enables OTP parent `'shutdown'` auto-intercept).
pub const FLAG_GEN_SERVER: u32 = 1 << 11;

// === `call_epoch` 4-state protocol (`[caller_gen: 28b | local_seq: 34b | state: 2b]`) ===
pub const CALL_STATE_MASK: u64 = 0b11;
pub const CALL_IDLE: u64 = 0b00;
pub const CALL_WAITING: u64 = 0b01;
pub const CALL_WRITING: u64 = 0b10;
pub const CALL_READY: u64 = 0b11;
pub const CALL_LOCAL_SEQ_BITS: u32 = 34;
pub const CALL_LOCAL_SEQ_MASK: u64 = (1u64 << CALL_LOCAL_SEQ_BITS) - 1;

const FAST_REPLY_COPY_MAX: usize = 24;
const FAST_REPLY_MANAGED_MAX: usize = 16;
const FAST_META_MANAGED: u8 = 0xFE;
const FAST_META_ENV_ONLY: u8 = 0xFF;

const CLOSED_PTR: *mut MsgHeader = usize::MAX as *mut MsgHeader;

/// Intrusive singly-linked MPSC header (8 Bytes).
#[repr(C)]
pub struct MsgHeader {
    pub next: AtomicPtr<MsgHeader>,
}

/// 80-byte heap mailbox node (`8B` link header + `4B` `target_gen` + `4B` `byte_len_kib` + `64B` `Envelope`).
#[repr(C, align(8))]
pub struct MsgNode {
    pub header: MsgHeader,
    pub target_gen: u32,
    pub byte_len_kib: u32,
    pub env: MaybeUninit<Envelope>,
}

const _: () = assert!(size_of::<MsgHeader>() == 8);
const _: () = assert!(size_of::<MsgNode>() == 80 && align_of::<MsgNode>() == 8);

// === Two-tier lock-free `MsgNode` recycling (TLS 512-node cache + 256-shard .bss lazy global pool) ===
const TLS_NODE_POOL_CAP: usize = 512;
const RECYCLE_BATCH_LEN: usize = 64;
const GLOBAL_RECYCLE_SHARDS: usize = 256;
const MAX_RECYCLE_PROBES: usize = 8;

#[repr(align(64))]
struct GlobalRecycleShard {
    head: AtomicPtr<MsgHeader>,
}

/// Zero-initialized `.bss` static array (`16 KiB` virtual address space; OS faults physical 4 KiB
/// pages strictly on demand for touched shards, so 2-core VMs touch only 1 page = 0 extra RAM
/// and 0 pointer indirection while 256-core servers scale across all 256 cache-padded lines).
static GLOBAL_MSG_RECYCLE: [GlobalRecycleShard; GLOBAL_RECYCLE_SHARDS] = [const {
    GlobalRecycleShard {
        head: AtomicPtr::new(ptr::null_mut()),
    }
}; GLOBAL_RECYCLE_SHARDS];

static ACTIVE_RECYCLE_MASK: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(15);

pub(crate) fn configure_recycle_shards(workers: usize) {
    let shards = workers
        .saturating_mul(2)
        .next_power_of_two()
        .clamp(4, GLOBAL_RECYCLE_SHARDS);
    ACTIVE_RECYCLE_MASK.fetch_max(shards - 1, Ordering::Relaxed);
}

struct LocalNodePool {
    ptrs: Vec<*mut MsgNode>,
    shard_cursor: usize,
}

impl Drop for LocalNodePool {
    fn drop(&mut self) {
        for ptr in self.ptrs.drain(..) {
            unsafe {
                std::alloc::dealloc(ptr.cast::<u8>(), std::alloc::Layout::new::<MsgNode>());
            }
        }
    }
}

thread_local! {
    static TLS_MSG_NODE_POOL: RefCell<LocalNodePool> = const {
        RefCell::new(LocalNodePool {
            ptrs: Vec::new(),
            shard_cursor: 0,
        })
    };
}

#[inline]
pub fn alloc_msg_node(target_gen: u32, byte_len_kib: u32, env: Envelope) -> *mut MsgNode {
    let raw = TLS_MSG_NODE_POOL
        .try_with(|pool| {
            let mut pool = pool.borrow_mut();
            if let Some(p) = pool.ptrs.pop() {
                return Some(p);
            }
            let mask = ACTIVE_RECYCLE_MASK.load(Ordering::Relaxed);
            let probes = (mask + 1).min(MAX_RECYCLE_PROBES);
            let start = pool.shard_cursor;
            pool.shard_cursor = (start + 1) & mask;
            for off in 0..probes {
                let idx = (start + off) & mask;
                if GLOBAL_MSG_RECYCLE[idx]
                    .head
                    .load(Ordering::Relaxed)
                    .is_null()
                {
                    continue;
                }
                let mut chain = GLOBAL_MSG_RECYCLE[idx]
                    .head
                    .swap(ptr::null_mut(), Ordering::AcqRel);
                if !chain.is_null() {
                    pool.shard_cursor = (idx + 1) & mask;
                    let first = chain.cast::<MsgNode>();
                    chain = unsafe { (*chain).next.load(Ordering::Relaxed) };
                    while !chain.is_null() {
                        let next = unsafe { (*chain).next.load(Ordering::Relaxed) };
                        if pool.ptrs.len() < TLS_NODE_POOL_CAP {
                            pool.ptrs.push(chain.cast::<MsgNode>());
                        } else {
                            unsafe {
                                std::alloc::dealloc(
                                    chain.cast::<u8>(),
                                    std::alloc::Layout::new::<MsgNode>(),
                                );
                            }
                        }
                        chain = next;
                    }
                    return Some(first);
                }
            }
            None
        })
        .ok()
        .flatten();

    let ptr = match raw {
        Some(p) => p,
        None => {
            let layout = std::alloc::Layout::new::<MsgNode>();
            let p = unsafe { std::alloc::alloc(layout) }.cast::<MsgNode>();
            if p.is_null() {
                std::alloc::handle_alloc_error(layout);
            }
            p
        }
    };

    unsafe {
        ptr.write(MsgNode {
            header: MsgHeader {
                next: AtomicPtr::new(ptr::null_mut()),
            },
            target_gen,
            byte_len_kib,
            env: MaybeUninit::new(env),
        });
    }
    ptr
}

static TAIL_SPLICE_TOMBSTONES: AtomicU64 = AtomicU64::new(0);

/// Returns total tail-splice tombstone nodes created across the process lifetime (invariant: 0).
#[inline]
pub fn tail_splice_tombstone_count() -> u64 {
    TAIL_SPLICE_TOMBSTONES.load(Ordering::Relaxed)
}

/// Allocate an uninitialized sentinel `MsgNode` shell (`env` uninit) from the two-tier lock-free pool.
#[inline]
fn alloc_empty_sentinel_node() -> *mut MsgNode {
    let raw = TLS_MSG_NODE_POOL
        .try_with(|pool| {
            let mut pool = pool.borrow_mut();
            if let Some(p) = pool.ptrs.pop() {
                return Some(p);
            }
            let mask = ACTIVE_RECYCLE_MASK.load(Ordering::Relaxed);
            let probes = (mask + 1).min(MAX_RECYCLE_PROBES);
            let start = pool.shard_cursor;
            pool.shard_cursor = (start + 1) & mask;
            for off in 0..probes {
                let idx = (start + off) & mask;
                if GLOBAL_MSG_RECYCLE[idx]
                    .head
                    .load(Ordering::Relaxed)
                    .is_null()
                {
                    continue;
                }
                let mut chain = GLOBAL_MSG_RECYCLE[idx]
                    .head
                    .swap(ptr::null_mut(), Ordering::AcqRel);
                if !chain.is_null() {
                    pool.shard_cursor = (idx + 1) & mask;
                    let first = chain.cast::<MsgNode>();
                    chain = unsafe { (*chain).next.load(Ordering::Relaxed) };
                    while !chain.is_null() {
                        let next = unsafe { (*chain).next.load(Ordering::Relaxed) };
                        if pool.ptrs.len() < TLS_NODE_POOL_CAP {
                            pool.ptrs.push(chain.cast::<MsgNode>());
                        } else {
                            unsafe {
                                std::alloc::dealloc(
                                    chain.cast::<u8>(),
                                    std::alloc::Layout::new::<MsgNode>(),
                                );
                            }
                        }
                        chain = next;
                    }
                    return Some(first);
                }
            }
            None
        })
        .ok()
        .flatten();

    let ptr = match raw {
        Some(p) => p,
        None => {
            let layout = std::alloc::Layout::new::<MsgNode>();
            let p = unsafe { std::alloc::alloc(layout) }.cast::<MsgNode>();
            if p.is_null() {
                std::alloc::handle_alloc_error(layout);
            }
            p
        }
    };
    unsafe {
        (*ptr).header.next = AtomicPtr::new(ptr::null_mut());
        (*ptr).target_gen = 0;
        (*ptr).byte_len_kib = 0;
    }
    ptr
}

/// Recycle a consumed `MsgNode` (whose `env` has ALREADY been moved out or dropped).
///
/// # Safety
/// `ptr` must be a uniquely owned heap `MsgNode` (never `&slot.mailbox_stub`).
#[inline]
pub unsafe fn recycle_empty_msg_node(ptr: *mut MsgNode) {
    let layout = std::alloc::Layout::new::<MsgNode>();
    let kept = TLS_MSG_NODE_POOL
        .try_with(|pool| {
            let mut pool = pool.borrow_mut();
            if pool.ptrs.len() < TLS_NODE_POOL_CAP {
                pool.ptrs.push(ptr);
                return true;
            }
            let mut batch_head: *mut MsgHeader = unsafe { &raw mut (*ptr).header };
            unsafe { (*batch_head).next.store(ptr::null_mut(), Ordering::Relaxed) };
            for _ in 1..RECYCLE_BATCH_LEN {
                if let Some(n) = pool.ptrs.pop() {
                    let hdr = unsafe { &raw mut (*n).header };
                    unsafe { (*hdr).next.store(batch_head, Ordering::Relaxed) };
                    batch_head = hdr;
                } else {
                    break;
                }
            }
            let mask = ACTIVE_RECYCLE_MASK.load(Ordering::Relaxed);
            let probes = (mask + 1).min(MAX_RECYCLE_PROBES);
            let start = pool.shard_cursor;
            for off in 0..probes {
                let idx = (start + off) & mask;
                if GLOBAL_MSG_RECYCLE[idx]
                    .head
                    .load(Ordering::Relaxed)
                    .is_null()
                    && GLOBAL_MSG_RECYCLE[idx]
                        .head
                        .compare_exchange(
                            ptr::null_mut(),
                            batch_head,
                            Ordering::Release,
                            Ordering::Relaxed,
                        )
                        .is_ok()
                {
                    pool.shard_cursor = (idx + 1) & mask;
                    return true;
                }
            }
            pool.shard_cursor = (start + 1) & mask;
            let mut cur = batch_head;
            while !cur.is_null() {
                let next = unsafe { (*cur).next.load(Ordering::Relaxed) };
                unsafe { std::alloc::dealloc(cur.cast::<u8>(), layout) };
                cur = next;
            }
            true
        })
        .unwrap_or(false);

    if !kept {
        unsafe { std::alloc::dealloc(ptr.cast::<u8>(), layout) };
    }
}

/// Bookmark entry in the 2-slot `recv_marks` ring (`make_ref()` O(1) mailbox watermark).
#[repr(C)]
#[derive(Copy, Clone)]
pub struct RecvMark {
    pub ref_id: u64,
    pub prev_node: *mut MsgHeader,
}

/// Compile-time static DropMap entry `(slot_index, drop_fn)` for Stackless Cranelift frames.
pub type FrameSlotDropFn = unsafe fn(*mut u64);
pub type StaticDropMap = &'static [&'static [(u16, FrameSlotDropFn)]];

/// Resource hook tied to a process's lifetime (e.g. active TCP socket or owned ETS table).
pub struct OwnedResource {
    pub id: u64,
    pub on_exit: fn(u64, Pid, &ExitReason),
}

/// Mutable lifecycle state guarded by `ProcessCold::link_lock` via `UnsafeCell`.
///
/// Once lazily allocated on a `ProcessSlot`, `ProcessCold` persists for the lifetime of
/// `ProcessTable` (reap clears fields and marks `sealed = true` under `link_lock`, never freeing
/// the block while concurrent `link`/`monitor` callers may hold `&ProcessCold`).
const COLD_FANOUT_HASH_THRESHOLD: usize = 8;

/// Adaptive link set (#34): 0-heap `SmallVec<[Pid; 2]>` for ordinary processes (`<= 2` links),
/// compact linear up to `8`, and automatic O(1) `HashSet` upgrade for high-fanout supervisors/gateways.
pub enum ColdLinkSet {
    Small(SmallVec<[Pid; 2]>),
    Hashed(std::collections::HashSet<Pid>),
}

impl Default for ColdLinkSet {
    #[inline]
    fn default() -> Self {
        Self::Small(SmallVec::new())
    }
}

impl ColdLinkSet {
    #[inline]
    pub fn new() -> Self {
        Self::default()
    }

    #[inline]
    pub fn len(&self) -> usize {
        match self {
            Self::Small(v) => v.len(),
            Self::Hashed(s) => s.len(),
        }
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[inline]
    pub fn insert(&mut self, pid: Pid) -> bool {
        match self {
            Self::Small(vec) => {
                if vec.contains(&pid) {
                    return false;
                }
                if vec.len() >= COLD_FANOUT_HASH_THRESHOLD {
                    let mut set: std::collections::HashSet<Pid> =
                        std::collections::HashSet::with_capacity(vec.len() * 2);
                    for p in vec.drain(..) {
                        set.insert(p);
                    }
                    set.insert(pid);
                    *self = Self::Hashed(set);
                } else {
                    vec.push(pid);
                }
                true
            }
            Self::Hashed(set) => set.insert(pid),
        }
    }

    #[inline]
    pub fn remove(&mut self, pid: Pid) -> bool {
        match self {
            Self::Small(vec) => {
                if let Some(pos) = vec.iter().position(|&p| p == pid) {
                    vec.swap_remove(pos);
                    true
                } else {
                    false
                }
            }
            Self::Hashed(set) => {
                let removed = set.remove(&pid);
                if set.len() <= 2 {
                    let mut small = SmallVec::new();
                    for &p in set.iter() {
                        small.push(p);
                    }
                    *self = Self::Small(small);
                }
                removed
            }
        }
    }

    #[inline]
    pub fn clear(&mut self) {
        match self {
            Self::Small(vec) => vec.clear(),
            Self::Hashed(_) => *self = Self::Small(SmallVec::new()),
        }
    }
}

pub enum ColdLinkIter {
    Small(smallvec::IntoIter<[Pid; 2]>),
    Hashed(std::collections::hash_set::IntoIter<Pid>),
}

impl Iterator for ColdLinkIter {
    type Item = Pid;
    #[inline]
    fn next(&mut self) -> Option<Pid> {
        match self {
            Self::Small(it) => it.next(),
            Self::Hashed(it) => it.next(),
        }
    }
}

impl IntoIterator for ColdLinkSet {
    type Item = Pid;
    type IntoIter = ColdLinkIter;
    #[inline]
    fn into_iter(self) -> ColdLinkIter {
        match self {
            Self::Small(v) => ColdLinkIter::Small(v.into_iter()),
            Self::Hashed(s) => ColdLinkIter::Hashed(s.into_iter()),
        }
    }
}

/// Adaptive monitor map (#34): 0-heap `SmallVec<[(u64, Pid); 2]>` up to `8`, automatically upgrading
/// to O(1) `HashMap<u64, Pid>` on high-fanout processes.
pub enum ColdMonitorMap {
    Small(SmallVec<[(u64, Pid); 2]>),
    Hashed(std::collections::HashMap<u64, Pid>),
}

impl Default for ColdMonitorMap {
    #[inline]
    fn default() -> Self {
        Self::Small(SmallVec::new())
    }
}

impl ColdMonitorMap {
    #[inline]
    pub fn new() -> Self {
        Self::default()
    }

    #[inline]
    pub fn len(&self) -> usize {
        match self {
            Self::Small(v) => v.len(),
            Self::Hashed(m) => m.len(),
        }
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[inline]
    pub fn insert(&mut self, mref_raw: u64, pid: Pid) {
        match self {
            Self::Small(vec) => {
                if vec.len() >= COLD_FANOUT_HASH_THRESHOLD {
                    let mut map: std::collections::HashMap<u64, Pid> =
                        std::collections::HashMap::with_capacity(vec.len() * 2);
                    for (k, v) in vec.drain(..) {
                        map.insert(k, v);
                    }
                    map.insert(mref_raw, pid);
                    *self = Self::Hashed(map);
                } else {
                    vec.push((mref_raw, pid));
                }
            }
            Self::Hashed(map) => {
                map.insert(mref_raw, pid);
            }
        }
    }

    #[inline]
    pub fn remove(&mut self, mref_raw: u64) -> Option<Pid> {
        match self {
            Self::Small(vec) => vec
                .iter()
                .position(|&(id, _)| id == mref_raw)
                .map(|pos| vec.swap_remove(pos).1),
            Self::Hashed(map) => {
                let out = map.remove(&mref_raw);
                if map.len() <= 2 {
                    let mut small = SmallVec::new();
                    for (&k, &v) in map.iter() {
                        small.push((k, v));
                    }
                    *self = Self::Small(small);
                }
                out
            }
        }
    }

    #[inline]
    pub fn clear(&mut self) {
        match self {
            Self::Small(vec) => vec.clear(),
            Self::Hashed(_) => *self = Self::Small(SmallVec::new()),
        }
    }
}

pub enum ColdMonitorIter {
    Small(smallvec::IntoIter<[(u64, Pid); 2]>),
    Hashed(std::collections::hash_map::IntoIter<u64, Pid>),
}

impl Iterator for ColdMonitorIter {
    type Item = (u64, Pid);
    #[inline]
    fn next(&mut self) -> Option<(u64, Pid)> {
        match self {
            Self::Small(it) => it.next(),
            Self::Hashed(it) => it.next(),
        }
    }
}

impl IntoIterator for ColdMonitorMap {
    type Item = (u64, Pid);
    type IntoIter = ColdMonitorIter;
    #[inline]
    fn into_iter(self) -> ColdMonitorIter {
        match self {
            Self::Small(v) => ColdMonitorIter::Small(v.into_iter()),
            Self::Hashed(m) => ColdMonitorIter::Hashed(m.into_iter()),
        }
    }
}

pub struct ColdData {
    pub sealed: bool,
    pub live_gen: u32,
    pub parent: Option<Pid>,
    pub registered_name: Option<u32>,
    pub links: ColdLinkSet,
    pub monitors_in: ColdMonitorMap,
    pub monitors_out: ColdMonitorMap,
    pub owned_resources: SmallVec<[OwnedResource; 2]>,
    pub joined_groups: SmallVec<[(u32, String); 1]>,
    pub exit_reason: Option<ExitReason>,
    pub static_drop_map: Option<StaticDropMap>,
}

impl Default for ColdData {
    fn default() -> Self {
        Self::new()
    }
}

impl ColdData {
    pub fn new() -> Self {
        Self {
            sealed: false,
            live_gen: 0,
            parent: None,
            registered_name: None,
            links: ColdLinkSet::new(),
            monitors_in: ColdMonitorMap::new(),
            monitors_out: ColdMonitorMap::new(),
            owned_resources: SmallVec::new(),
            joined_groups: SmallVec::new(),
            exit_reason: None,
            static_drop_map: None,
        }
    }

    #[inline]
    pub fn is_live_for(&self, expected_gen: u32) -> bool {
        !self.sealed && self.live_gen == (expected_gen & GEN_MASK) && (self.live_gen & 1) == 1
    }

    #[inline]
    pub fn reset_for_spawn(&mut self, live_gen: u32, parent: Option<Pid>) {
        self.sealed = false;
        self.live_gen = live_gen & GEN_MASK;
        self.parent = parent;
        self.registered_name = None;
        self.links.clear();
        self.monitors_in.clear();
        self.monitors_out.clear();
        self.owned_resources.clear();
        self.joined_groups.clear();
        self.exit_reason = None;
        self.static_drop_map = None;
    }
}

/// Slot-persistent lazy cold extension block (`0 B` until first `link`/`monitor`/`register`/`pg`,
/// then reused across slot incarnations with zero UAF and zero re-allocation churn).
pub struct ProcessCold {
    link_lock: AtomicU8,
    pub heap_bytes: std::sync::atomic::AtomicUsize,
    data: UnsafeCell<ColdData>,
}

// SAFETY: `ColdData` is accessed exclusively while holding `link_lock`.
unsafe impl Send for ProcessCold {}
unsafe impl Sync for ProcessCold {}

impl Default for ProcessCold {
    fn default() -> Self {
        Self::new()
    }
}

impl ProcessCold {
    #[inline]
    pub fn new() -> Self {
        Self {
            link_lock: AtomicU8::new(0),
            heap_bytes: std::sync::atomic::AtomicUsize::new(0),
            data: UnsafeCell::new(ColdData::new()),
        }
    }

    #[inline]
    pub fn with_live_gen(live_gen: u32, parent: Option<Pid>) -> Self {
        let mut d = ColdData::new();
        d.sealed = false;
        d.live_gen = live_gen & GEN_MASK;
        d.parent = parent;
        Self {
            link_lock: AtomicU8::new(0),
            heap_bytes: std::sync::atomic::AtomicUsize::new(0),
            data: UnsafeCell::new(d),
        }
    }

    #[inline]
    pub fn lock(&self) -> ColdLockGuard<'_> {
        let mut spins = 0u32;
        while self
            .link_lock
            .compare_exchange_weak(0, 1, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            while self.link_lock.load(Ordering::Relaxed) != 0 {
                spins = spins.wrapping_add(1);
                if spins < 32 {
                    std::hint::spin_loop();
                } else {
                    std::thread::yield_now();
                }
            }
        }
        ColdLockGuard(self)
    }
}

pub struct ColdLockGuard<'a>(&'a ProcessCold);

impl Deref for ColdLockGuard<'_> {
    type Target = ColdData;
    #[inline(always)]
    fn deref(&self) -> &Self::Target {
        unsafe { &*self.0.data.get() }
    }
}

impl DerefMut for ColdLockGuard<'_> {
    #[inline(always)]
    fn deref_mut(&mut self) -> &mut Self::Target {
        unsafe { &mut *self.0.data.get() }
    }
}

impl Drop for ColdLockGuard<'_> {
    #[inline]
    fn drop(&mut self) {
        self.0.link_lock.store(0, Ordering::Release);
    }
}

/// Acquire two `ProcessCold` spinlocks in deterministic `slot_a < slot_b` order (deadlock-free).
#[inline]
pub fn lock_two_cold<'a>(
    slot_a: u32,
    cold_a: &'a ProcessCold,
    slot_b: u32,
    cold_b: &'a ProcessCold,
) -> (ColdLockGuard<'a>, Option<ColdLockGuard<'a>>) {
    if slot_a == slot_b {
        (cold_a.lock(), None)
    } else if slot_a < slot_b {
        let g1 = cold_a.lock();
        let g2 = cold_b.lock();
        (g1, Some(g2))
    } else {
        let g2 = cold_b.lock();
        let g1 = cold_a.lock();
        (g1, Some(g2))
    }
}

/// Return code of a Stackless Cranelift or native Rust process step execution.
#[repr(C)]
#[derive(Debug)]
pub enum StepOutcome {
    Yielded { reds_used: i64 },
    WaitReceive { timeout_ms: u64, reds_used: i64 },
    WaitCall { timeout_ms: u64, reds_used: i64 },
    Hibernate { reds_used: i64 },
    Exited { reason: ExitReason, reds_used: i64 },
}

/// Low-level C-ABI compatible step function pointer stored in `ConsumerZone.resume_fn`.
pub type JitResumeFn =
    unsafe fn(pcb: *const ProcessSlot, ctx_ptr: *mut (), reds_left: i64) -> i64;

pub enum ScanOutcome {
    Matched(Envelope),
    BudgetExhausted,
    NoMatch,
}

const SKIP_LEN_MASK: u32 = 0x003F_FFFF; // 22 bits (0..4,194,303), wraps mod-16 above 2M
const SKIP_LEN_WRAP_TO: u32 = 0x0020_0000;
const JIT_WAIT_SHIFT: u32 = 22;
const JIT_WAIT_MASK: u32 = 0xF; // 4 bits (0..15)
const JIT_WORDS_SHIFT: u32 = 26;
const JIT_WORDS_MASK: u32 = 0x3F; // 6 bits (0..63; 63 = heap overflow)

const WORKER_IDX_MASK: u16 = 0x0FFF; // 12 bits (0..4095 workers)
const RECV_MARK_CURSOR_BIT: u16 = 1 << 12;
const RECV_MARK_MASK_SHIFT: u32 = 13;
const RECV_MARK_MASK_BITS: u16 = 0b11 << RECV_MARK_MASK_SHIFT;
const CODE_EPOCH_PINNED_BIT: u16 = 1 << 15;

/// Consumer-exclusive Cache Line 1 fields (`56 Bytes`, offsets `64..120`).
#[repr(C)]
pub struct ConsumerZone {
    pub mailbox_tail: *mut MsgHeader,   // 8B (64..72)
    pub save_cursor: *mut MsgHeader,    // 8B (72..80)
    pub save_prev: *mut MsgHeader,      // 8B (80..88)
    pub wait_timer_handle: u64,         // 8B (88..96): FULL 64-bit TimerHandle [gen:32 | slot:32]
    pub timer_epoch: u32,               // 4B (96..100): monotonic per-slot wakeup & spawn epoch
    pub skip_and_jit_meta: u32,         // 4B (100..104): [jit_words_len:6 | jit_wait_kind:4 | save_skipped_len:22]
    pub resume_state: u32,              // 4B (104..108): [resume_site:16 | entry_idx:16] or generic state
    pub wait_op_or_spill_cap: u16,      // 2B (108..110): wait_op_idx (ColdJit) or spill_frame_cap (DropMap)
    pub worker_and_marks: u16,          // 2B (110..112): [code_pinned:1 | mark_mask:2 | mark_cursor:1 | timer_worker:12]
    pub resume_fn: Option<JitResumeFn>, // 8B (112..120)
}

impl ConsumerZone {
    #[inline(always)]
    pub fn wait_timer_worker(&self) -> u16 {
        self.worker_and_marks & WORKER_IDX_MASK
    }

    #[inline(always)]
    pub fn set_wait_timer_worker(&mut self, worker: u16) {
        self.worker_and_marks =
            (self.worker_and_marks & !WORKER_IDX_MASK) | (worker & WORKER_IDX_MASK);
    }

    #[inline(always)]
    pub fn recv_mark_cursor(&self) -> u8 {
        u8::from((self.worker_and_marks & RECV_MARK_CURSOR_BIT) != 0)
    }

    #[inline(always)]
    pub fn set_recv_mark_cursor(&mut self, cur: u8) {
        if (cur & 1) != 0 {
            self.worker_and_marks |= RECV_MARK_CURSOR_BIT;
        } else {
            self.worker_and_marks &= !RECV_MARK_CURSOR_BIT;
        }
    }

    #[inline(always)]
    pub fn recv_mark_mask(&self) -> u8 {
        ((self.worker_and_marks & RECV_MARK_MASK_BITS) >> RECV_MARK_MASK_SHIFT) as u8
    }

    #[inline(always)]
    pub fn set_recv_mark_mask(&mut self, mask: u8) {
        self.worker_and_marks = (self.worker_and_marks & !RECV_MARK_MASK_BITS)
            | (((mask as u16) & 0b11) << RECV_MARK_MASK_SHIFT);
    }

    #[inline(always)]
    pub fn set_code_epoch(&mut self, epoch: u32) {
        if epoch != 0 {
            self.worker_and_marks |= CODE_EPOCH_PINNED_BIT;
        } else {
            self.worker_and_marks &= !CODE_EPOCH_PINNED_BIT;
        }
    }

    #[inline(always)]
    pub fn save_skipped_len(&self) -> u32 {
        self.skip_and_jit_meta & SKIP_LEN_MASK
    }

    #[inline(always)]
    pub fn set_save_skipped_len(&mut self, len: u32) {
        self.skip_and_jit_meta =
            (self.skip_and_jit_meta & !SKIP_LEN_MASK) | (len & SKIP_LEN_MASK);
    }

    #[inline(always)]
    pub fn inc_save_skipped_len(&mut self) -> u32 {
        let cur = self.skip_and_jit_meta & SKIP_LEN_MASK;
        let next = if cur >= 0x003F_FFF0 {
            SKIP_LEN_WRAP_TO | ((cur.wrapping_add(1)) & 15)
        } else {
            cur + 1
        };
        self.skip_and_jit_meta = (self.skip_and_jit_meta & !SKIP_LEN_MASK) | next;
        next
    }

    #[inline(always)]
    pub fn jit_wait_kind(&self) -> u8 {
        ((self.skip_and_jit_meta >> JIT_WAIT_SHIFT) & JIT_WAIT_MASK) as u8
    }

    #[inline(always)]
    pub fn set_jit_wait_kind(&mut self, kind: u8) {
        let cleared = self.skip_and_jit_meta & !(JIT_WAIT_MASK << JIT_WAIT_SHIFT);
        self.skip_and_jit_meta = cleared | (((kind as u32) & JIT_WAIT_MASK) << JIT_WAIT_SHIFT);
    }

    #[inline(always)]
    pub fn jit_words_len(&self) -> u8 {
        ((self.skip_and_jit_meta >> JIT_WORDS_SHIFT) & JIT_WORDS_MASK) as u8
    }

    #[inline(always)]
    pub fn set_jit_words_len(&mut self, len: u8) {
        let cleared = self.skip_and_jit_meta & !(JIT_WORDS_MASK << JIT_WORDS_SHIFT);
        self.skip_and_jit_meta = cleared | (((len as u32) & JIT_WORDS_MASK) << JIT_WORDS_SHIFT);
    }
}

/// Consumer-exclusive Cache Lines 2..4 (`192 Bytes`, offsets `128..320`):
/// Full 16-word `inline_frame` (`128..256`) + 64B `spill_frame_ptr` / 64-bit `wait_deadline_us` /
/// telemetry / 2-slot `recv_marks` (`256..320`).
#[repr(C)]
pub struct FrameZone {
    pub inline_frame: [u64; 16],      // 128B (offsets 128..256): ALL 16 words for checkpoint state!
    pub spill_frame_ptr: *mut u64,    // 8B   (offset 256): tagged SlimActorHeap / spill / rare_aux ptr
    pub wait_deadline_us: u64,        // 8B   (offset 264): 64-bit monotonic deadline (us since start + 1)
    pub reductions_total: AtomicU64,  // 8B   (offset 272)
    pub max_mailbox_len: AtomicU32,   // 4B   (offset 280)
    pub approx_qbytes_kib: AtomicU32, // 4B   (offset 284; touched ONLY when msg >= 1 KiB)
    pub recv_marks: [RecvMark; 2],    // 32B  (offsets 288..320)
}

/// 320-byte (5 × 64B cache lines) cache-isolated Process Control Block (PCB).
#[repr(C, align(64))]
pub struct ProcessSlot {
    // === Cache Line 0 (Bytes 0..64): Cross-Core Shared Atomic Zone ===
    pub generation: AtomicU32,              // 4B: low 28 bits; odd = live, even = free
    pub flags: AtomicU32,                   // 4B: state + signal/scheduling token flags
    pub mailbox_head: AtomicPtr<MsgHeader>, // 8B: Vyukov MPSC producer swap tail pointer
    pub mailbox_stub: MsgHeader,            // 8B: embedded sentinel (0 heap nodes when idle)
    pub approx_qlen: AtomicU32,             // 4B: approximate queue depth for sender backpressure
    pub home_worker: AtomicU16,             // 2B: last executing worker index (cache affinity)
    pub sched_hops: AtomicU8,               // 1B: consecutive `next_slot` direct-handoff hops
    pub fast_reply_meta: AtomicU8,          // 1B: fast sync-reply inline length / managed tag
    pub call_epoch: AtomicU64,              // 8B: [caller_gen:28 | seq:34 | state:2] 4-state reply guard
    pub fast_reply: UnsafeCell<[u64; 3]>,   // 24B: <=24B fast reply buffer (guarded by `Writing`)

    // === Cache Line 1 (Bytes 64..128): Consumer-Exclusive Cursors (56B) + Persistent `cold` Ptr (8B) ===
    pub consumer: UnsafeCell<ConsumerZone>, // 56B (Bytes 64..120)
    pub cold: AtomicPtr<ProcessCold>,       // 8B  (Bytes 120..128; null = 0B, persistent once allocated)

    // === Cache Lines 2, 3 & 4 (Bytes 128..320): 128B Inline Frame + 64B Spill/Telemetry/Marks ===
    pub frame: UnsafeCell<FrameZone>,       // 192B (Bytes 128..320)
}

const _: () = assert!(size_of::<ConsumerZone>() == 56);
const _: () = assert!(size_of::<FrameZone>() == 192);
const _: () = assert!(size_of::<ProcessSlot>() == 320);
const _: () = assert!(align_of::<ProcessSlot>() == 64);
const _: () = assert!(offset_of!(ProcessSlot, consumer) == 64);
const _: () = assert!(offset_of!(ProcessSlot, cold) == 120);
const _: () = assert!(offset_of!(ProcessSlot, frame) == 128);
const _: () = assert!(offset_of!(FrameZone, spill_frame_ptr) == 128);

unsafe impl Send for ProcessSlot {}
unsafe impl Sync for ProcessSlot {}

impl ProcessSlot {
    /// Initialize a zeroed `ProcessSlot` in place inside a `ProcessPage`.
    ///
    /// # Safety
    /// `slot_ptr` must point to valid, aligned, exclusively owned memory for a `ProcessSlot`.
    pub unsafe fn init_zeroed_in_place(slot_ptr: *mut Self) {
        unsafe {
            ptr::write_bytes(slot_ptr, 0, 1);
            let stub_ptr = &raw mut (*slot_ptr).mailbox_stub;
            (*stub_ptr).next = AtomicPtr::new(ptr::null_mut());
            (*slot_ptr).mailbox_head = AtomicPtr::new(stub_ptr);
            (*slot_ptr).cold = AtomicPtr::new(ptr::null_mut());
            let cz = (*slot_ptr).consumer.get();
            (*cz).mailbox_tail = stub_ptr;
            (*cz).save_cursor = stub_ptr;
            (*cz).save_prev = stub_ptr;
        }
    }

    #[inline(always)]
    pub fn stub_ptr(&self) -> *mut MsgHeader {
        (&raw const self.mailbox_stub).cast_mut()
    }

    /// Exclusive access to `ConsumerZone` (`STATE_RUNNING` / `STATE_EXITING` / pre-enqueue spawn).
    ///
    /// # Safety
    /// Caller must hold exclusive `FLAG_SCHEDULED` ownership of this slot.
    #[inline(always)]
    #[allow(clippy::mut_from_ref)]
    pub unsafe fn consumer_mut(&self) -> &mut ConsumerZone {
        unsafe { &mut *self.consumer.get() }
    }

    /// Exclusive access to `FrameZone` (`STATE_RUNNING` / `STATE_EXITING` / pre-enqueue spawn).
    ///
    /// # Safety
    /// Caller must hold exclusive `FLAG_SCHEDULED` ownership of this slot.
    #[inline(always)]
    #[allow(clippy::mut_from_ref)]
    pub unsafe fn frame_mut(&self) -> &mut FrameZone {
        unsafe { &mut *self.frame.get() }
    }

    const INLINE_HEAP_SHIFT: u32 = 20;
    const INLINE_HEAP_MASK: u64 = (1u64 << Self::INLINE_HEAP_SHIFT) - 1;
    const INLINE_HEAP_OVERFLOW: u64 = Self::INLINE_HEAP_MASK;

    #[inline(always)]
    pub fn reductions_total_relaxed(&self) -> u64 {
        unsafe { (*self.frame.get()).reductions_total.load(Ordering::Relaxed) >> Self::INLINE_HEAP_SHIFT }
    }

    /// Add `delta` reductions on the owning consumer worker while preserving inline 20-bit `heap_bytes` units.
    #[inline(always)]
    pub fn add_reductions_relaxed(&self, delta: u64) {
        let rt_cell = unsafe { &(*self.frame.get()).reductions_total };
        let cur = rt_cell.load(Ordering::Relaxed);
        let next_reds = (cur >> Self::INLINE_HEAP_SHIFT).wrapping_add(delta);
        rt_cell.store(
            (next_reds << Self::INLINE_HEAP_SHIFT) | (cur & Self::INLINE_HEAP_MASK),
            Ordering::Relaxed,
        );
    }

    #[inline(always)]
    pub fn max_mailbox_len_relaxed(&self) -> u32 {
        unsafe { (*self.frame.get()).max_mailbox_len.load(Ordering::Relaxed) }
    }

    #[inline(always)]
    pub fn approx_qbytes_kib_relaxed(&self) -> u32 {
        unsafe { (*self.frame.get()).approx_qbytes_kib.load(Ordering::Relaxed) }
    }

    #[inline(always)]
    pub fn save_skipped_len_relaxed(&self) -> u32 {
        unsafe { (*self.consumer.get()).save_skipped_len() }
    }

    #[inline]
    pub fn heap_bytes_relaxed(&self) -> usize {
        let units = unsafe {
            (*self.frame.get()).reductions_total.load(Ordering::Relaxed) & Self::INLINE_HEAP_MASK
        };
        if units == 0 {
            0
        } else if units < Self::INLINE_HEAP_OVERFLOW {
            (units as usize) * 16
        } else {
            self.cold_opt().map_or(
                ((Self::INLINE_HEAP_OVERFLOW - 1) as usize) * 16,
                |c| c.heap_bytes.load(Ordering::Relaxed),
            )
        }
    }

    #[inline]
    pub fn set_heap_bytes_relaxed(&self, bytes: usize) {
        let rt_cell = unsafe { &(*self.frame.get()).reductions_total };
        let cur_hi = rt_cell.load(Ordering::Relaxed) & !Self::INLINE_HEAP_MASK;
        if bytes == 0 {
            rt_cell.store(cur_hi, Ordering::Relaxed);
            if let Some(c) = self.cold_opt() {
                c.heap_bytes.store(0, Ordering::Relaxed);
            }
        } else {
            let units = bytes.div_ceil(16);
            if (units as u64) < Self::INLINE_HEAP_OVERFLOW {
                rt_cell.store(cur_hi | (units as u64), Ordering::Relaxed);
            } else {
                rt_cell.store(cur_hi | Self::INLINE_HEAP_OVERFLOW, Ordering::Relaxed);
                if let Some(c) = self.get_or_init_cold() {
                    c.heap_bytes.store(bytes, Ordering::Relaxed);
                }
            }
        }
    }

    /// Return `&ProcessCold` if already allocated on this slot (without allocating).
    /// Safe against concurrent reaping because `ProcessCold` persists until `ProcessTable::drop`.
    #[inline]
    pub fn cold_opt(&self) -> Option<&ProcessCold> {
        let p = self.cold.load(Ordering::Acquire);
        if p.is_null() {
            None
        } else {
            Some(unsafe { &*p })
        }
    }

    /// Lazily materialize persistent `ProcessCold` on demand via lock-free `compare_exchange`.
    /// Returns `None` if the slot is currently `STATE_FREE` or `EXITING`.
    #[inline]
    pub fn get_or_init_cold(&self) -> Option<&ProcessCold> {
        let f = self.flags.load(Ordering::Acquire);
        let st = f & STATE_MASK;
        if st == STATE_FREE || st == STATE_EXITING || (f & FLAG_EXITING) != 0 {
            return None;
        }
        let cur = self.cold.load(Ordering::Acquire);
        if !cur.is_null() {
            return Some(unsafe { &*cur });
        }
        let live_gen = self.generation.load(Ordering::Acquire) & GEN_MASK;
        if (live_gen & 1) == 0 {
            return None;
        }
        let fresh = Box::into_raw(Box::new(ProcessCold::with_live_gen(live_gen, None)));
        match self
            .cold
            .compare_exchange(ptr::null_mut(), fresh, Ordering::AcqRel, Ordering::Acquire)
        {
            Ok(_) => Some(unsafe { &*fresh }),
            Err(actual) => {
                unsafe { drop(Box::from_raw(fresh)) };
                if actual.is_null() {
                    None
                } else {
                    Some(unsafe { &*actual })
                }
            }
        }
    }

    /// Drop persistent `ProcessCold` ONLY during `ProcessTable::drop` when the entire runtime shuts down.
    ///
    /// # Safety
    /// Must only be called when `ProcessTable` has exclusive `&mut` ownership (all workers joined).
    #[inline]
    pub unsafe fn free_persistent_cold_on_table_drop(&mut self) {
        let p = *self.cold.get_mut();
        if !p.is_null() {
            *self.cold.get_mut() = ptr::null_mut();
            unsafe { drop(Box::from_raw(p)) };
        }
    }

    /// Prepare a free slot for a newly spawned process, advancing its odd live generation,
    /// reusing any persistent `ProcessCold` with **0 heap allocation**, and resetting `mailbox_stub`.
    ///
    /// `cold_parent`:
    /// - `None` => plain `spawn`: do not allocate `ProcessCold` if null; if already non-null, unseal & reset it.
    /// - `Some(parent_opt)` => `spawn_link` / `spawn_monitor` / `gen_server`: ensure `ProcessCold` is present with `parent = parent_opt`.
    ///
    /// # Safety
    /// Caller must hold exclusive allocation ownership of this free slot from `ProcessTable`.
    #[inline]
    pub unsafe fn activate_for_spawn(
        &self,
        home_worker: u16,
        initial_flags: u32,
        cold_parent: Option<Option<Pid>>,
    ) -> u32 {
        let prev_gen = self.generation.load(Ordering::Relaxed) & GEN_MASK;
        let mut next_gen = (prev_gen.wrapping_add(1)) & GEN_MASK;
        if (next_gen & 1) == 0 {
            next_gen = (next_gen.wrapping_add(1)) & GEN_MASK;
        }
        if next_gen == 0 {
            next_gen = 1;
        }

        let stub = self.stub_ptr();
        self.mailbox_stub.next.store(ptr::null_mut(), Ordering::Relaxed);
        self.mailbox_head.store(stub, Ordering::Relaxed);
        self.approx_qlen.store(0, Ordering::Relaxed);
        self.home_worker.store(home_worker, Ordering::Relaxed);
        self.sched_hops.store(0, Ordering::Relaxed);
        self.fast_reply_meta.store(0, Ordering::Relaxed);

        let prev_local_seq = (self.call_epoch.load(Ordering::Relaxed) >> 2) & CALL_LOCAL_SEQ_MASK;
        let next_local_seq = (prev_local_seq.wrapping_add(1)) & CALL_LOCAL_SEQ_MASK;
        let init_token = ((next_gen as u64) << CALL_LOCAL_SEQ_BITS) | next_local_seq;
        self.call_epoch
            .store((init_token << 2) | CALL_IDLE, Ordering::Relaxed);

        let existing_cold = self.cold.load(Ordering::Acquire);
        match (existing_cold.is_null(), cold_parent) {
            (true, None) => {}
            (true, Some(parent_opt)) => {
                let fresh =
                    Box::into_raw(Box::new(ProcessCold::with_live_gen(next_gen, parent_opt)));
                self.cold.store(fresh, Ordering::Release);
            }
            (false, parent_req) => {
                let cold_ref = unsafe { &*existing_cold };
                cold_ref.heap_bytes.store(0, Ordering::Relaxed);
                let mut g = cold_ref.lock();
                g.reset_for_spawn(next_gen, parent_req.flatten());
            }
        }

        let cz = unsafe { self.consumer_mut() };
        cz.mailbox_tail = stub;
        cz.save_cursor = stub;
        cz.save_prev = stub;
        cz.wait_timer_handle = 0;
        cz.timer_epoch = cz.timer_epoch.wrapping_add(1).max(1);
        cz.skip_and_jit_meta = 0;
        cz.resume_state = 0;
        cz.wait_op_or_spill_cap = 0;
        cz.worker_and_marks = home_worker & WORKER_IDX_MASK;
        cz.resume_fn = None;

        let fz = unsafe { self.frame_mut() };
        fz.inline_frame = [0; 16];
        fz.spill_frame_ptr = ptr::null_mut();
        fz.wait_deadline_us = u64::MAX;
        fz.reductions_total.store(0, Ordering::Relaxed);
        fz.max_mailbox_len.store(0, Ordering::Relaxed);
        fz.approx_qbytes_kib.store(0, Ordering::Relaxed);
        fz.recv_marks = [
            RecvMark { ref_id: 0, prev_node: ptr::null_mut() },
            RecvMark { ref_id: 0, prev_node: ptr::null_mut() },
        ];

        let flags = (initial_flags
            & !(STATE_MASK | FLAG_KILLED | FLAG_EXITING | FLAG_NOTIFIED | FLAG_TIMEOUT_FIRED))
            | STATE_RUNNABLE
            | FLAG_SCHEDULED
            | FLAG_STUB_LINKED;
        self.flags.store(flags, Ordering::Release);
        self.generation.store(next_gen, Ordering::Release);
        next_gen
    }

    /// Wait-free producer push with final-action `target_gen` stamping and optional KiB accounting.
    /// Small inline messages (`<= 40B`, `extra_kib == 0`) touch **ONLY Cache Line 0**!
    #[inline]
    pub fn push_envelope_for_gen(
        &self,
        target_gen: u32,
        extra_kib: u32,
        env: Envelope,
    ) -> Result<(u32, u32), Envelope> {
        let expected_gen = target_gen & GEN_MASK;
        if (self.generation.load(Ordering::Acquire) & GEN_MASK) != expected_gen
            || (expected_gen & 1) == 0
        {
            return Err(env);
        }
        let f = self.flags.load(Ordering::Acquire);
        let st = f & STATE_MASK;
        if st == STATE_FREE || st == STATE_EXITING || (f & FLAG_EXITING) != 0 {
            return Err(env);
        }

        let kib = extra_kib.max(env.boxed_kib_hint());
        let node = alloc_msg_node(expected_gen, kib, env);
        let hdr = unsafe { &raw mut (*node).header };
        let mut prev = self.mailbox_head.load(Ordering::Acquire);
        loop {
            if prev == CLOSED_PTR {
                let my_env = unsafe { (*node).env.assume_init_read() };
                unsafe { recycle_empty_msg_node(node) };
                return Err(my_env);
            }
            match self.mailbox_head.compare_exchange_weak(
                prev,
                hdr,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => break,
                Err(actual) => prev = actual,
            }
        }
        let qlen = (self
            .approx_qlen
            .fetch_add(1, Ordering::Relaxed)
            .wrapping_add(1)) as i32;
        let qlen_u32 = qlen.max(1) as u32;
        let qbytes_kib = if kib > 0 {
            let raw = unsafe {
                (*self.frame.get())
                    .approx_qbytes_kib
                    .fetch_add(kib, Ordering::Relaxed)
                    .wrapping_add(kib)
            };
            (raw as i32).max(0) as u32
        } else if qlen_u32 >= 64 {
            (self.approx_qbytes_kib_relaxed() as i32).max(0) as u32
        } else {
            0
        };
        unsafe { (*prev).next.store(hdr, Ordering::Release) };
        Ok((qlen_u32, qbytes_kib))
    }

    /// Backwards-compatible helper stamping the slot's current live generation.
    #[inline]
    pub fn push_envelope(&self, env: Envelope) -> Result<u32, Envelope> {
        let g = self.generation.load(Ordering::Acquire) & GEN_MASK;
        self.push_envelope_for_gen(g, 0, env).map(|(qlen, _)| qlen)
    }

    #[inline(always)]
    fn sub_dequeued_accounting(&self, byte_len_kib: u32) {
        self.approx_qlen.fetch_sub(1, Ordering::Relaxed);
        if byte_len_kib > 0 {
            unsafe {
                (*self.frame.get())
                    .approx_qbytes_kib
                    .fetch_sub(byte_len_kib, Ordering::Relaxed);
            }
        }
    }

    #[allow(dead_code)]
    #[cold]
    unsafe fn abort_closed_push(&self, my_node: *mut MsgNode) -> Envelope {
        let my_hdr = unsafe { &raw mut (*my_node).header };
        let tail_after = self.mailbox_head.swap(CLOSED_PTR, Ordering::AcqRel);
        let my_env = unsafe { (*my_node).env.assume_init_read() };
        if tail_after != my_hdr && tail_after != CLOSED_PTR {
            let mut cur = my_hdr;
            while cur != tail_after {
                let mut next = unsafe { (*cur).next.load(Ordering::Acquire) };
                while next.is_null() {
                    std::hint::spin_loop();
                    next = unsafe { (*cur).next.load(Ordering::Acquire) };
                }
                if cur != my_hdr {
                    let n = cur.cast::<MsgNode>();
                    unsafe {
                        (*n).env.assume_init_drop();
                        recycle_empty_msg_node(n);
                    }
                }
                cur = next;
            }
            let last_n = tail_after.cast::<MsgNode>();
            unsafe {
                (*last_n).env.assume_init_drop();
                recycle_empty_msg_node(last_n);
            }
        }
        unsafe { recycle_empty_msg_node(my_node) };
        my_env
    }

    /// Record a `make_ref()` watermark in the 2-slot `recv_marks` ring (`O(1)`).
    ///
    /// # Safety
    /// Caller must hold exclusive consumer ownership (`STATE_RUNNING`).
    #[inline]
    pub unsafe fn set_recv_mark(&self, ref_id: u64) {
        let head_snapshot = self.mailbox_head.load(Ordering::Acquire);
        if head_snapshot == CLOSED_PTR {
            return;
        }
        let cz = unsafe { self.consumer_mut() };
        let fz = unsafe { self.frame_mut() };
        let cur = cz.recv_mark_cursor();
        let slot_idx = (cur as usize) & 1;
        fz.recv_marks[slot_idx] = RecvMark {
            ref_id,
            prev_node: head_snapshot,
        };
        cz.set_recv_mark_mask(cz.recv_mark_mask() | (1u8 << slot_idx));
        cz.set_recv_mark_cursor((cur.wrapping_add(1)) & 1);
    }

    #[inline]
    unsafe fn fixup_marks_on_node_retire(
        &self,
        retired: *mut MsgHeader,
        replacement: *mut MsgHeader,
    ) {
        let cz = unsafe { self.consumer_mut() };
        let mask = cz.recv_mark_mask();
        if mask == 0 {
            return;
        }
        let fz = unsafe { self.frame_mut() };
        if (mask & 1) != 0 && fz.recv_marks[0].prev_node == retired {
            fz.recv_marks[0].prev_node = replacement;
        }
        if (mask & 2) != 0 && fz.recv_marks[1].prev_node == retired {
            fz.recv_marks[1].prev_node = replacement;
        }
    }

    /// Clear a matching `recv_marks` bookmark slot once consumed.
    ///
    /// # Safety
    /// Caller must hold exclusive consumer ownership (`STATE_RUNNING`).
    #[inline]
    pub unsafe fn clear_recv_mark(&self, ref_id: u64) {
        let cz = unsafe { self.consumer_mut() };
        let mut mask = cz.recv_mark_mask();
        if mask == 0 {
            return;
        }
        let fz = unsafe { self.frame_mut() };
        if (mask & 1) != 0 && fz.recv_marks[0].ref_id == ref_id {
            mask &= !1;
        }
        if (mask & 2) != 0 && fz.recv_marks[1].ref_id == ref_id {
            mask &= !2;
        }
        cz.set_recv_mark_mask(mask);
    }

    /// Reset selective `receive` cursor pointers back to `mailbox_tail`.
    ///
    /// # Safety
    /// Caller must hold exclusive consumer ownership (`STATE_RUNNING`).
    #[inline(always)]
    pub unsafe fn reset_save_cursor(&self) {
        let cz = unsafe { self.consumer_mut() };
        cz.save_prev = cz.mailbox_tail;
        cz.save_cursor = cz.mailbox_tail;
        cz.set_save_skipped_len(0);
    }

    /// Fast sequential pop from the front of the mailbox (`gen_server` & head-matching `receive`),
    /// discarding any cross-generation stale nodes (`data_node.target_gen != live_gen`).
    ///
    /// # Safety
    /// Caller must hold exclusive consumer ownership (`STATE_RUNNING`).
    #[inline]
    pub unsafe fn pop_front_envelope(&self) -> Option<Envelope> {
        let stub = self.stub_ptr();
        let live_gen = self.generation.load(Ordering::Relaxed) & GEN_MASK;
        let cz = unsafe { self.consumer_mut() };
        loop {
            let tail = cz.mailbox_tail;
            let next = unsafe { (*tail).next.load(Ordering::Acquire) };
            if next.is_null() {
                return None;
            }
            unsafe { self.fixup_marks_on_node_retire(tail, next) };
            if tail == stub {
                self.flags.fetch_and(!FLAG_STUB_LINKED, Ordering::Relaxed);
            } else {
                unsafe { recycle_empty_msg_node(tail.cast::<MsgNode>()) };
            }
            cz.mailbox_tail = next;
            cz.save_prev = next;
            cz.save_cursor = next;
            cz.set_save_skipped_len(0);

            if next == stub {
                continue;
            }
            let data_node = next.cast::<MsgNode>();
            let kib = unsafe { (*data_node).byte_len_kib };
            let node_gen = unsafe { (*data_node).target_gen };
            let env = unsafe { (*data_node).env.assume_init_read() };
            if env.kind == u8::MAX {
                // Tombstone sentinel from an earlier tail-end selective splice (already accounted).
                continue;
            }
            self.sub_dequeued_accounting(kib);
            if node_gen != live_gen {
                // Final-action generation mismatch (stale in-flight push from prior incarnation): drop silently.
                drop(env);
                continue;
            }
            return Some(env);
        }
    }

    #[inline]
    unsafe fn retire_matched_or_stale_at_cursor(
        &self,
        mut prev: *mut MsgHeader,
        cand: *mut MsgHeader,
        data_node: *mut MsgNode,
        reset_cursor_on_done: bool,
    ) -> Envelope {
        let stub = self.stub_ptr();
        let cz = unsafe { self.consumer_mut() };
        let kib = unsafe { (*data_node).byte_len_kib };
        self.sub_dequeued_accounting(kib);

        if prev == cz.mailbox_tail {
            let env = unsafe { (*data_node).env.assume_init_read() };
            unsafe { self.fixup_marks_on_node_retire(prev, cand) };
            if prev == stub {
                self.flags.fetch_and(!FLAG_STUB_LINKED, Ordering::Relaxed);
            } else {
                unsafe { recycle_empty_msg_node(prev.cast::<MsgNode>()) };
            }
            cz.mailbox_tail = cand;
            if reset_cursor_on_done {
                unsafe { self.reset_save_cursor() };
            } else {
                cz.save_prev = cand;
                cz.save_cursor = cand;
            }
            return env;
        }

        let after_cand = unsafe { (*cand).next.load(Ordering::Acquire) };
        if !after_cand.is_null() {
            let env = unsafe { (*data_node).env.assume_init_read() };
            unsafe {
                self.fixup_marks_on_node_retire(cand, prev);
                (*prev).next.store(after_cand, Ordering::Relaxed);
                recycle_empty_msg_node(data_node);
                if reset_cursor_on_done {
                    self.reset_save_cursor();
                }
            }
            return env;
        }

        // Protocol 5.2 (INV-1): Zero-spin, zero-tombstone Vyukov MPSC tail selective splice.
        // Read `mailbox_head` FIRST before touching `stub` or spinning!
        let head_now = self.mailbox_head.load(Ordering::Acquire);
        if head_now == cand {
            // `cand` is currently the true MPSC tail! If `&mailbox_stub` is linked earlier in the
            // chain (front dummy sentinel or interior bookmark-jumped sentinel), retire `stub`
            // first so we can swap `stub` onto `mailbox_head` and recycle `cand` immediately!
            if (self.flags.load(Ordering::Relaxed) & FLAG_STUB_LINKED) != 0 {
                if cz.mailbox_tail == stub {
                    let first_real = unsafe { (*stub).next.load(Ordering::Acquire) };
                    debug_assert!(!first_real.is_null(), "prev != mailbox_tail implies stub.next != null");
                    let dummy = alloc_empty_sentinel_node();
                    let dummy_hdr = unsafe { &raw mut (*dummy).header };
                    unsafe {
                        (*dummy_hdr).next.store(first_real, Ordering::Relaxed);
                        self.fixup_marks_on_node_retire(stub, dummy_hdr);
                    }
                    if cz.save_prev == stub {
                        cz.save_prev = dummy_hdr;
                    }
                    if cz.save_cursor == stub {
                        cz.save_cursor = dummy_hdr;
                    }
                    cz.mailbox_tail = dummy_hdr;
                    self.flags.fetch_and(!FLAG_STUB_LINKED, Ordering::Relaxed);
                } else {
                    let mut before_stub = cz.mailbox_tail;
                    while !before_stub.is_null() && before_stub != cand {
                        let nxt = unsafe { (*before_stub).next.load(Ordering::Acquire) };
                        if nxt == stub {
                            let after_stub = unsafe { (*stub).next.load(Ordering::Acquire) };
                            if !after_stub.is_null() {
                                unsafe {
                                    self.fixup_marks_on_node_retire(stub, before_stub);
                                    (*before_stub).next.store(after_stub, Ordering::Relaxed);
                                }
                                if prev == stub {
                                    prev = before_stub;
                                }
                                if cz.save_prev == stub {
                                    cz.save_prev = before_stub;
                                }
                                if cz.save_cursor == stub {
                                    cz.save_cursor = before_stub;
                                }
                                self.flags.fetch_and(!FLAG_STUB_LINKED, Ordering::Relaxed);
                            }
                            break;
                        }
                        before_stub = nxt;
                    }
                }
            }

            if (self.flags.load(Ordering::Relaxed) & FLAG_STUB_LINKED) == 0 {
                self.mailbox_stub
                    .next
                    .store(ptr::null_mut(), Ordering::Relaxed);
                self.flags.fetch_or(FLAG_STUB_LINKED, Ordering::Relaxed);
                let old_head = self.mailbox_head.swap(stub, Ordering::AcqRel);
                if old_head != CLOSED_PTR {
                    unsafe { (*old_head).next.store(stub, Ordering::Release) };
                }
                if old_head == cand {
                    let env = unsafe { (*data_node).env.assume_init_read() };
                    unsafe {
                        self.fixup_marks_on_node_retire(cand, prev);
                        (*prev).next.store(stub, Ordering::Relaxed);
                        recycle_empty_msg_node(data_node);
                        if reset_cursor_on_done {
                            self.reset_save_cursor();
                        }
                    }
                    return env;
                }
            }
        }

        // Branch A (`head_now != cand` or concurrent producer raced `swap`): a producer ALREADY
        // swapped `mailbox_head` away from `cand` and is guaranteed to publish `(*cand).next != null`.
        let mut next_published = unsafe { (*cand).next.load(Ordering::Acquire) };
        let mut spins = 0u32;
        while next_published.is_null() && self.mailbox_head.load(Ordering::Acquire) != CLOSED_PTR {
            if spins < 128 {
                std::hint::spin_loop();
                spins += 1;
            } else {
                std::thread::yield_now();
            }
            next_published = unsafe { (*cand).next.load(Ordering::Acquire) };
        }
        if !next_published.is_null() {
            let env = unsafe { (*data_node).env.assume_init_read() };
            unsafe {
                self.fixup_marks_on_node_retire(cand, prev);
                (*prev).next.store(next_published, Ordering::Relaxed);
                recycle_empty_msg_node(data_node);
                if reset_cursor_on_done {
                    self.reset_save_cursor();
                }
            }
            return env;
        }

        TAIL_SPLICE_TOMBSTONES.fetch_add(1, Ordering::Relaxed);
        let env = unsafe { (*data_node).env.assume_init_read() };
        unsafe {
            (*data_node).byte_len_kib = 0;
            (*data_node).env.write(Envelope {
                kind: u8::MAX,
                inline_len: 0,
                variant_tag: 0,
                type_tag_id: 0,
                sender_or_mref: 0,
                reply_token: 0,
                payload: [0; 40],
            });
            if reset_cursor_on_done {
                self.reset_save_cursor();
            }
        }
        env
    }

    /// Selective `receive` scan with `save_prev` O(1) splicing, final-action `target_gen` drop,
    /// 2-slot `recv_marks` bookmark jump, and `1` reduction charged per `16` skipped messages.
    ///
    /// # Safety
    /// Caller must hold exclusive consumer ownership (`STATE_RUNNING`).
    pub unsafe fn selective_receive_scan(
        &self,
        mark_ref: Option<u64>,
        reds_left: &mut i64,
        mut matcher: impl FnMut(&Envelope) -> bool,
    ) -> ScanOutcome {
        let stub = self.stub_ptr();
        let live_gen = self.generation.load(Ordering::Relaxed) & GEN_MASK;
        let cz = unsafe { self.consumer_mut() };
        let fz = unsafe { self.frame_mut() };

        if let Some(target_ref) = mark_ref {
            let mask = cz.recv_mark_mask();
            if cz.save_cursor == cz.mailbox_tail && mask != 0 {
                for (slot_idx, mark) in fz.recv_marks.iter().enumerate() {
                    if (mask & (1 << slot_idx)) != 0 && mark.ref_id == target_ref {
                        let jump_prev = mark.prev_node;
                        if !jump_prev.is_null() {
                            cz.save_prev = jump_prev;
                            cz.save_cursor = jump_prev;
                        }
                        break;
                    }
                }
            }
        }

        let mut skipped_this_call = 0u32;
        loop {
            if *reds_left <= 0 {
                return ScanOutcome::BudgetExhausted;
            }
            let prev = cz.save_prev;
            let cand = unsafe { (*prev).next.load(Ordering::Acquire) };
            if cand.is_null() {
                return ScanOutcome::NoMatch;
            }

            if cand == stub {
                let after_stub = unsafe { (*stub).next.load(Ordering::Acquire) };
                if after_stub.is_null() {
                    return ScanOutcome::NoMatch;
                }
                unsafe { self.fixup_marks_on_node_retire(stub, prev) };
                unsafe { (*prev).next.store(after_stub, Ordering::Relaxed) };
                self.flags.fetch_and(!FLAG_STUB_LINKED, Ordering::Relaxed);
                continue;
            }

            let data_node = cand.cast::<MsgNode>();
            let env_ref = unsafe { (*data_node).env.assume_init_ref() };

            if env_ref.kind == u8::MAX {
                let after_tomb = unsafe { (*cand).next.load(Ordering::Acquire) };
                if !after_tomb.is_null() {
                    unsafe {
                        self.fixup_marks_on_node_retire(cand, prev);
                        (*prev).next.store(after_tomb, Ordering::Relaxed);
                        recycle_empty_msg_node(data_node);
                    }
                    continue;
                }
                return ScanOutcome::NoMatch;
            }

            if unsafe { (*data_node).target_gen } != live_gen {
                let stale = unsafe {
                    self.retire_matched_or_stale_at_cursor(prev, cand, data_node, false)
                };
                drop(stale);
                continue;
            }

            if matcher(env_ref) {
                if let Some(r) = mark_ref {
                    unsafe { self.clear_recv_mark(r) };
                }
                let env = unsafe {
                    self.retire_matched_or_stale_at_cursor(prev, cand, data_node, true)
                };
                return ScanOutcome::Matched(env);
            }

            cz.save_prev = cand;
            cz.save_cursor = cand;
            let _ = cz.inc_save_skipped_len();
            skipped_this_call += 1;
            if (skipped_this_call & 15) == 0 {
                *reds_left -= 1;
            }
        }
    }

    /// Rewind selective `receive` cursor to `mailbox_tail` (or jump in O(1) to `recv_marks[mark_ref]`).
    ///
    /// # Safety
    /// Caller must hold exclusive consumer ownership (`STATE_RUNNING`).
    #[inline]
    pub unsafe fn cursor_rewind(&self, mark_ref: Option<u64>) {
        unsafe { self.reset_save_cursor() };
        if let Some(target_ref) = mark_ref.filter(|&r| r != 0) {
            let cz = unsafe { self.consumer_mut() };
            let fz = unsafe { self.frame_mut() };
            let mask = cz.recv_mark_mask();
            if mask != 0 {
                for (slot_idx, mark) in fz.recv_marks.iter().enumerate() {
                    if (mask & (1 << slot_idx)) != 0 && mark.ref_id == target_ref {
                        let jump_prev = mark.prev_node;
                        if !jump_prev.is_null() {
                            cz.save_prev = jump_prev;
                            cz.save_cursor = jump_prev;
                        }
                        break;
                    }
                }
            }
        }
    }

    /// Peek the current candidate envelope at `(*save_prev).next`, automatically unlinking
    /// any passed `mailbox_stub`, interior tombstone nodes, or cross-generation stale nodes.
    ///
    /// # Safety
    /// Caller must hold exclusive consumer ownership (`STATE_RUNNING`).
    #[inline]
    pub unsafe fn cursor_peek(&self) -> Option<&Envelope> {
        let stub = self.stub_ptr();
        let live_gen = self.generation.load(Ordering::Relaxed) & GEN_MASK;
        let cz = unsafe { self.consumer_mut() };
        loop {
            let prev = cz.save_prev;
            let cand = unsafe { (*prev).next.load(Ordering::Acquire) };
            if cand.is_null() {
                return None;
            }
            if cand == stub {
                let after_stub = unsafe { (*stub).next.load(Ordering::Acquire) };
                if after_stub.is_null() {
                    return None;
                }
                unsafe {
                    self.fixup_marks_on_node_retire(stub, prev);
                    (*prev).next.store(after_stub, Ordering::Relaxed);
                }
                self.flags.fetch_and(!FLAG_STUB_LINKED, Ordering::Relaxed);
                continue;
            }
            let data_node = cand.cast::<MsgNode>();
            let env_ref = unsafe { (*data_node).env.assume_init_ref() };
            if env_ref.kind == u8::MAX {
                let after_tomb = unsafe { (*cand).next.load(Ordering::Acquire) };
                if !after_tomb.is_null() {
                    unsafe {
                        self.fixup_marks_on_node_retire(cand, prev);
                        (*prev).next.store(after_tomb, Ordering::Relaxed);
                        recycle_empty_msg_node(data_node);
                    }
                    continue;
                }
                return None;
            }
            if unsafe { (*data_node).target_gen } != live_gen {
                let stale = unsafe {
                    self.retire_matched_or_stale_at_cursor(prev, cand, data_node, false)
                };
                drop(stale);
                continue;
            }
            return Some(env_ref);
        }
    }

    /// Splice and take ownership of the current candidate envelope at `(*save_prev).next` in O(1),
    /// resetting `save_prev` / `save_cursor` back to `mailbox_tail`.
    ///
    /// # Safety
    /// Caller must hold exclusive consumer ownership (`STATE_RUNNING`).
    #[inline]
    pub unsafe fn cursor_take(&self, clear_mark: Option<u64>) -> Option<Envelope> {
        let _ = unsafe { self.cursor_peek() }?;
        let stub = self.stub_ptr();
        let cz = unsafe { self.consumer_mut() };
        let prev = cz.save_prev;
        let cand = unsafe { (*prev).next.load(Ordering::Acquire) };
        if cand.is_null() || cand == stub {
            return None;
        }
        let data_node = cand.cast::<MsgNode>();
        if let Some(r) = clear_mark.filter(|&r| r != 0) {
            unsafe { self.clear_recv_mark(r) };
        }
        Some(unsafe { self.retire_matched_or_stale_at_cursor(prev, cand, data_node, true) })
    }

    /// Advance `save_prev` past the current unmatched candidate envelope.
    ///
    /// # Safety
    /// Caller must hold exclusive consumer ownership (`STATE_RUNNING`).
    #[inline]
    pub unsafe fn cursor_skip(&self) -> u32 {
        let stub = self.stub_ptr();
        let cz = unsafe { self.consumer_mut() };
        let prev = cz.save_prev;
        let cand = unsafe { (*prev).next.load(Ordering::Acquire) };
        if !cand.is_null() && cand != stub {
            cz.save_prev = cand;
            cz.save_cursor = cand;
            cz.inc_save_skipped_len()
        } else {
            cz.save_skipped_len()
        }
    }

    /// Re-insert embedded `mailbox_stub` before parking in `STATE_WAITING` when drained
    /// so 1,000,000 idle actors retain **0 heap `MsgNode`s**.
    ///
    /// # Safety
    /// Caller must hold exclusive consumer ownership (`STATE_RUNNING`).
    #[inline]
    pub unsafe fn restub_if_drained(&self) {
        let stub = self.stub_ptr();
        let cz = unsafe { self.consumer_mut() };
        let tail = cz.mailbox_tail;
        if tail == stub || (self.flags.load(Ordering::Relaxed) & FLAG_STUB_LINKED) != 0 {
            return;
        }
        if !unsafe { (*tail).next.load(Ordering::Acquire) }.is_null() {
            return;
        }
        if self.mailbox_head.load(Ordering::Acquire) != tail {
            return;
        }
        self.mailbox_stub
            .next
            .store(ptr::null_mut(), Ordering::Relaxed);
        self.flags.fetch_or(FLAG_STUB_LINKED, Ordering::Relaxed);
        let prev = self.mailbox_head.swap(stub, Ordering::AcqRel);
        if prev == CLOSED_PTR {
            return;
        }
        unsafe { (*prev).next.store(stub, Ordering::Release) };
        if prev == tail {
            unsafe {
                self.fixup_marks_on_node_retire(tail, stub);
                recycle_empty_msg_node(tail.cast::<MsgNode>());
            }
            cz.mailbox_tail = stub;
            cz.save_prev = stub;
            cz.save_cursor = stub;
            cz.set_save_skipped_len(0);
        }
    }

    /// Flush all pending `SysDown` envelopes matching `mref_raw` (`demonitor(mref, flush: true)`).
    ///
    /// # Safety
    /// Caller must hold exclusive consumer ownership (`STATE_RUNNING`).
    pub unsafe fn flush_monitor_down(&self, mref_raw: u64) -> usize {
        let cz = unsafe { self.consumer_mut() };
        let saved_prev = cz.save_prev;
        let saved_cur = cz.save_cursor;
        let saved_skip = cz.save_skipped_len();
        unsafe { self.reset_save_cursor() };
        let mut flushed = 0usize;
        let mut unlimited = i64::MAX;
        while let ScanOutcome::Matched(_down_env) = unsafe {
            self.selective_receive_scan(None, &mut unlimited, |env| {
                env.kind == (crate::envelope::EnvelopeKind::SysDown as u8)
                    && env.sender_or_mref == mref_raw
            })
        } {
            flushed += 1;
        }
        if flushed == 0 {
            cz.save_prev = saved_prev;
            cz.save_cursor = saved_cur;
            cz.set_save_skipped_len(saved_skip);
        }
        flushed
    }

    // === 4-State `gen_server:call` Fast Sync-Reply Slot (`[caller_gen:28 | seq:34 | state:2]`) ===

    /// Arm the 64-bit generation-bound fast-reply waiting token on the caller PCB.
    ///
    /// # Safety
    /// Caller must hold exclusive consumer ownership (`STATE_RUNNING`) of `self`.
    #[inline(always)]
    pub unsafe fn alloc_call_token(&self, arm_fast_slot: bool) -> u64 {
        let mut cur = self.call_epoch.load(Ordering::Relaxed);
        if (cur & CALL_STATE_MASK) != CALL_IDLE {
            unsafe { self.cleanup_stale_fast_reply() };
            cur = self.call_epoch.load(Ordering::Relaxed);
        }
        let caller_gen = (self.generation.load(Ordering::Relaxed) & GEN_MASK) as u64;
        let prev_local = (cur >> 2) & CALL_LOCAL_SEQ_MASK;
        let next_local = (prev_local.wrapping_add(1) & CALL_LOCAL_SEQ_MASK).max(1);
        let token = (caller_gen << CALL_LOCAL_SEQ_BITS) | next_local;
        self.fast_reply_meta.store(
            if arm_fast_slot { 0 } else { FAST_META_ENV_ONLY },
            Ordering::Relaxed,
        );
        self.call_epoch
            .store((token << 2) | CALL_WAITING, Ordering::Release);
        token
    }

    /// Arms `CALL_WAITING` with fast-reply slot enabled and returns the 48-bit call token.
    ///
    /// # Safety
    /// Must be called exclusively by the worker currently executing `self`.
    #[inline(always)]
    pub unsafe fn arm_call_waiting(&self) -> u64 {
        unsafe { self.alloc_call_token(true) }
    }

    pub fn try_write_fast_reply<R: Send + 'static>(
        &self,
        reply_token: u64,
        val: R,
    ) -> Result<bool, R> {
        if self.fast_reply_meta.load(Ordering::Relaxed) == FAST_META_ENV_ONLY {
            return Err(val);
        }
        let can_copy = !needs_drop::<R>()
            && size_of::<R>() <= FAST_REPLY_COPY_MAX
            && align_of::<R>() <= 8;
        let can_managed = needs_drop::<R>()
            && size_of::<R>() <= FAST_REPLY_MANAGED_MAX
            && align_of::<R>() <= 8;

        let expected = (reply_token << 2) | CALL_WAITING;
        if !can_copy && !can_managed {
            return if self.call_epoch.load(Ordering::Acquire) == expected {
                Ok(false)
            } else {
                Err(val)
            };
        }

        // Single 64-bit CAS atomically verifies `caller_gen` (top 28 bits of `reply_token`),
        // `local_seq` (low 34 bits), AND `CALL_WAITING` state — zero cross-incarnation ABA!
        if self
            .call_epoch
            .compare_exchange(
                expected,
                (reply_token << 2) | CALL_WRITING,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_err()
        {
            return Err(val);
        }

        let buf_ptr = self.fast_reply.get().cast::<u8>();
        if can_copy {
            let sz = size_of::<R>();
            if sz > 0 {
                unsafe {
                    ptr::copy_nonoverlapping((&raw const val).cast::<u8>(), buf_ptr, sz);
                }
            }
            std::mem::forget(val);
            self.fast_reply_meta.store(sz as u8, Ordering::Relaxed);
        } else {
            let val = ManuallyDrop::new(val);
            let sz = size_of::<R>();
            if sz > 0 {
                unsafe {
                    ptr::copy_nonoverlapping((&raw const *val).cast::<u8>(), buf_ptr, sz);
                }
            }
            unsafe fn drop_fast_in_place<T>(p: *mut u8) {
                unsafe { ptr::drop_in_place(p.cast::<T>()) };
            }
            let drop_fn: unsafe fn(*mut u8) = drop_fast_in_place::<R>;
            unsafe {
                (*self.fast_reply.get())[2] = drop_fn as usize as u64;
            }
            self.fast_reply_meta
                .store(FAST_META_MANAGED, Ordering::Relaxed);
        }

        self.call_epoch
            .store((reply_token << 2) | CALL_READY, Ordering::Release);
        Ok(true)
    }

    /// Consume a ready fast-reply value matching `reply_token` and reset `call_epoch` to `CALL_IDLE`.
    ///
    /// # Safety
    /// Caller must hold exclusive consumer ownership (`STATE_RUNNING`) and match type `R`.
    pub unsafe fn try_take_fast_reply<R: 'static>(&self, reply_token: u64) -> Option<R> {
        let ready = (reply_token << 2) | CALL_READY;
        let cur = self.call_epoch.load(Ordering::Acquire);
        if cur != ready {
            return None;
        }
        let buf_ptr = self.fast_reply.get().cast::<u8>();
        let val = unsafe { ptr::read(buf_ptr.cast::<R>()) };
        self.fast_reply_meta.store(0, Ordering::Relaxed);
        self.call_epoch
            .store((reply_token << 2) | CALL_IDLE, Ordering::Release);
        Some(val)
    }

    /// Clean up any pending or unconsumed fast-reply state on timeout or exit.
    ///
    /// # Safety
    /// Caller must hold exclusive consumer (`STATE_RUNNING`) or reaper (`STATE_EXITING`) ownership.
    pub unsafe fn cleanup_stale_fast_reply(&self) {
        let live_gen = (self.generation.load(Ordering::Relaxed) & GEN_MASK) as u64;
        loop {
            let cur = self.call_epoch.load(Ordering::Acquire);
            let st = cur & CALL_STATE_MASK;
            let local_seq = (cur >> 2) & CALL_LOCAL_SEQ_MASK;
            let next_local = (local_seq.wrapping_add(1)) & CALL_LOCAL_SEQ_MASK;
            let next_token = (live_gen << CALL_LOCAL_SEQ_BITS) | next_local;
            match st {
                CALL_IDLE => return,
                CALL_WAITING => {
                    if self
                        .call_epoch
                        .compare_exchange(
                            cur,
                            (next_token << 2) | CALL_IDLE,
                            Ordering::AcqRel,
                            Ordering::Acquire,
                        )
                        .is_ok()
                    {
                        self.fast_reply_meta.store(0, Ordering::Relaxed);
                        return;
                    }
                }
                CALL_WRITING => {
                    std::hint::spin_loop();
                }
                CALL_READY => {
                    let meta = self.fast_reply_meta.swap(0, Ordering::Relaxed);
                    if meta == FAST_META_MANAGED {
                        let raw_fn = unsafe { (*self.fast_reply.get())[2] };
                        if raw_fn != 0 {
                            let drop_fn: unsafe fn(*mut u8) =
                                unsafe { std::mem::transmute(raw_fn as usize) };
                            unsafe { drop_fn(self.fast_reply.get().cast::<u8>()) };
                        }
                    }
                    self.call_epoch
                        .store((next_token << 2) | CALL_IDLE, Ordering::Release);
                    return;
                }
                _ => unreachable!(),
            }
        }
    }

    /// Release spillover frame, invoke `resume_fn` / static `DropMap` destructors, and drain mailbox.
    ///
    /// # Safety
    /// Caller must hold exclusive `STATE_EXITING` reaper ownership of this slot.
    pub unsafe fn seal_and_cleanup_on_exit(&self) {
        unsafe { self.cleanup_stale_fast_reply() };

        let cz = unsafe { self.consumer_mut() };
        if let Some(f) = cz.resume_fn.take() {
            unsafe {
                let _ = f(self as *const Self, ptr::null_mut(), -1);
            }
        }

        let fz = unsafe { self.frame_mut() };
        let mut has_static_drop_map = false;
        if let Some(cold) = self.cold_opt() {
            let g = cold.lock();
            if let Some(drop_map) = g.static_drop_map {
                has_static_drop_map = true;
                if let Some(entries) = drop_map.get(cz.resume_state as usize) {
                    for &(slot_idx, drop_fn) in *entries {
                        if (slot_idx as usize) < 16 {
                            unsafe { drop_fn(&raw mut fz.inline_frame[slot_idx as usize]) };
                        } else if !fz.spill_frame_ptr.is_null()
                            && ((slot_idx as usize) - 16) < (cz.wait_op_or_spill_cap as usize)
                        {
                            unsafe {
                                drop_fn(fz.spill_frame_ptr.add((slot_idx as usize) - 16));
                            }
                        }
                    }
                }
            }
        }

        if has_static_drop_map && !fz.spill_frame_ptr.is_null() && cz.wait_op_or_spill_cap > 0 {
            let layout =
                std::alloc::Layout::array::<u64>(cz.wait_op_or_spill_cap as usize).unwrap();
            unsafe { std::alloc::dealloc(fz.spill_frame_ptr.cast::<u8>(), layout) };
            fz.spill_frame_ptr = ptr::null_mut();
            cz.wait_op_or_spill_cap = 0;
        }

        let stub = self.stub_ptr();
        let last = self.mailbox_head.swap(CLOSED_PTR, Ordering::AcqRel);
        if last != CLOSED_PTR {
            let init_tail = cz.mailbox_tail;
            let mut cur = init_tail;
            loop {
                let done = cur == last;
                let next = if done {
                    ptr::null_mut()
                } else {
                    let mut n = unsafe { (*cur).next.load(Ordering::Acquire) };
                    while n.is_null() {
                        std::hint::spin_loop();
                        n = unsafe { (*cur).next.load(Ordering::Acquire) };
                    }
                    n
                };
                if cur != init_tail && cur != stub {
                    let data_node = cur.cast::<MsgNode>();
                    unsafe {
                        if (*data_node).env.assume_init_ref().kind != u8::MAX {
                            (*data_node).env.assume_init_drop();
                        }
                        recycle_empty_msg_node(data_node);
                    }
                } else if cur == init_tail && cur != stub {
                    unsafe { recycle_empty_msg_node(cur.cast::<MsgNode>()) };
                }
                if done {
                    break;
                }
                cur = next;
            }
        }
        self.mailbox_stub
            .next
            .store(ptr::null_mut(), Ordering::Relaxed);
        cz.mailbox_tail = stub;
        cz.save_prev = stub;
        cz.save_cursor = stub;
        cz.set_recv_mark_mask(0);
        self.approx_qlen.store(0, Ordering::Relaxed);
        fz.approx_qbytes_kib.store(0, Ordering::Relaxed);
    }

    /// Shrink drained mailbox stub and unused spillover frame upon process hibernation.
    ///
    /// # Safety
    /// Caller must hold exclusive consumer ownership (`STATE_RUNNING`).
    pub unsafe fn hibernate_shrink(&self) {
        unsafe { self.restub_if_drained() };
        let cz = unsafe { self.consumer_mut() };
        let fz = unsafe { self.frame_mut() };
        let has_static_drop = self
            .cold_opt()
            .is_some_and(|c| c.lock().static_drop_map.is_some());
        if has_static_drop
            && !fz.spill_frame_ptr.is_null()
            && cz.wait_op_or_spill_cap > 0
            && cz.resume_state == 0
        {
            let layout =
                std::alloc::Layout::array::<u64>(cz.wait_op_or_spill_cap as usize).unwrap();
            unsafe { std::alloc::dealloc(fz.spill_frame_ptr.cast::<u8>(), layout) };
            fz.spill_frame_ptr = ptr::null_mut();
            cz.wait_op_or_spill_cap = 0;
        }
    }
}
