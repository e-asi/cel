//! 320-byte cache-line isolated `ProcessSlot` (PCB) with strict `UnsafeCell` aliasing soundness,
//! 72-byte `MsgNode` with TLS + batch-swap lock-free node recycling, embedded Vyukov `mailbox_stub`,
//! 4-state `call_epoch` fast reply slot, 2-slot `recv_marks` ring, static `DropMap`, and lazy
//! `AtomicPtr<ProcessCold>` local lifecycle state.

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

// === `call_epoch` 4-state protocol (`[seq: 62b | state: 2b]`) ===
pub const CALL_STATE_MASK: u64 = 0b11;
pub const CALL_IDLE: u64 = 0b00;
pub const CALL_WAITING: u64 = 0b01;
pub const CALL_WRITING: u64 = 0b10;
pub const CALL_READY: u64 = 0b11;

const FAST_REPLY_COPY_MAX: usize = 24;
const FAST_REPLY_MANAGED_MAX: usize = 16;
const FAST_META_MANAGED: u8 = 0xFE;

const CLOSED_PTR: *mut MsgHeader = usize::MAX as *mut MsgHeader;
/// Tombstone sentinel stored in `ProcessSlot.cold` once reaped so late callers never lazily allocate `ProcessCold`.
const COLD_SEALED: *mut ProcessCold = usize::MAX as *mut ProcessCold;

/// Intrusive singly-linked MPSC header (8 Bytes).
#[repr(C)]
pub struct MsgHeader {
    pub next: AtomicPtr<MsgHeader>,
}

/// 72-byte heap mailbox node (`8B` link header + `64B` `Envelope`).
#[repr(C)]
pub struct MsgNode {
    pub header: MsgHeader,
    pub env: MaybeUninit<Envelope>,
}

const _: () = assert!(size_of::<MsgHeader>() == 8);
const _: () = assert!(size_of::<MsgNode>() == 72 && align_of::<MsgNode>() == 8);

// === Two-tier lock-free `MsgNode` recycling (TLS 512-node cache + 16-shard 64-batch global pool) ===
const TLS_NODE_POOL_CAP: usize = 512;
const RECYCLE_BATCH_LEN: usize = 64;
const GLOBAL_RECYCLE_SHARDS: usize = 16;

#[repr(align(64))]
struct GlobalRecycleShard {
    head: AtomicPtr<MsgHeader>,
}

static GLOBAL_MSG_RECYCLE: [GlobalRecycleShard; GLOBAL_RECYCLE_SHARDS] = [
    GlobalRecycleShard { head: AtomicPtr::new(ptr::null_mut()) },
    GlobalRecycleShard { head: AtomicPtr::new(ptr::null_mut()) },
    GlobalRecycleShard { head: AtomicPtr::new(ptr::null_mut()) },
    GlobalRecycleShard { head: AtomicPtr::new(ptr::null_mut()) },
    GlobalRecycleShard { head: AtomicPtr::new(ptr::null_mut()) },
    GlobalRecycleShard { head: AtomicPtr::new(ptr::null_mut()) },
    GlobalRecycleShard { head: AtomicPtr::new(ptr::null_mut()) },
    GlobalRecycleShard { head: AtomicPtr::new(ptr::null_mut()) },
    GlobalRecycleShard { head: AtomicPtr::new(ptr::null_mut()) },
    GlobalRecycleShard { head: AtomicPtr::new(ptr::null_mut()) },
    GlobalRecycleShard { head: AtomicPtr::new(ptr::null_mut()) },
    GlobalRecycleShard { head: AtomicPtr::new(ptr::null_mut()) },
    GlobalRecycleShard { head: AtomicPtr::new(ptr::null_mut()) },
    GlobalRecycleShard { head: AtomicPtr::new(ptr::null_mut()) },
    GlobalRecycleShard { head: AtomicPtr::new(ptr::null_mut()) },
    GlobalRecycleShard { head: AtomicPtr::new(ptr::null_mut()) },
];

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
pub fn alloc_msg_node(env: Envelope) -> *mut MsgNode {
    let raw = TLS_MSG_NODE_POOL
        .try_with(|pool| {
            let mut pool = pool.borrow_mut();
            if let Some(p) = pool.ptrs.pop() {
                return Some(p);
            }
            let start = pool.shard_cursor;
            for off in 0..GLOBAL_RECYCLE_SHARDS {
                let idx = (start + off) & (GLOBAL_RECYCLE_SHARDS - 1);
                let mut chain = GLOBAL_MSG_RECYCLE[idx]
                    .head
                    .swap(ptr::null_mut(), Ordering::AcqRel);
                if !chain.is_null() {
                    pool.shard_cursor = (idx + 1) & (GLOBAL_RECYCLE_SHARDS - 1);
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
            env: MaybeUninit::new(env),
        });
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
            let start = pool.shard_cursor;
            for off in 0..GLOBAL_RECYCLE_SHARDS {
                let idx = (start + off) & (GLOBAL_RECYCLE_SHARDS - 1);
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
                    pool.shard_cursor = (idx + 1) & (GLOBAL_RECYCLE_SHARDS - 1);
                    return true;
                }
            }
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
pub struct ColdData {
    pub parent: Option<Pid>,
    pub registered_name: Option<u32>,
    pub links: SmallVec<[Pid; 2]>,
    pub monitors_in: SmallVec<[(u64, Pid); 2]>,
    pub monitors_out: SmallVec<[(u64, Pid); 2]>,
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
            parent: None,
            registered_name: None,
            links: SmallVec::new(),
            monitors_in: SmallVec::new(),
            monitors_out: SmallVec::new(),
            owned_resources: SmallVec::new(),
            joined_groups: SmallVec::new(),
            exit_reason: None,
            static_drop_map: None,
        }
    }
}

/// Lazy cold extension block allocated only on demand (`link`, `monitor`, `register`, `pg`, etc.).
pub struct ProcessCold {
    link_lock: AtomicU8,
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
            data: UnsafeCell::new(ColdData::new()),
        }
    }

    #[inline]
    pub fn with_parent(parent: Option<Pid>) -> Self {
        let mut d = ColdData::new();
        d.parent = parent;
        Self {
            link_lock: AtomicU8::new(0),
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

/// Consumer-exclusive Cache Line 1 fields (`56 Bytes`, offsets `64..120`).
#[repr(C)]
pub struct ConsumerZone {
    pub mailbox_tail: *mut MsgHeader,   // 8B
    pub save_cursor: *mut MsgHeader,    // 8B
    pub save_prev: *mut MsgHeader,      // 8B
    pub active_wait_timer: u64,         // 8B
    pub timer_epoch: u32,               // 4B
    pub resume_state: u32,              // 4B
    pub resume_fn: Option<JitResumeFn>, // 8B
    pub code_epoch: u64,                // 8B
}

/// Consumer-exclusive Cache Lines 2..4 (`192 Bytes`, offsets `128..320`):
/// 128B `inline_frame` (`128..256`) + 64B spill/telemetry/2-slot `recv_marks` (`256..320`).
#[repr(C)]
pub struct FrameZone {
    pub inline_frame: [u64; 16],      // 128B (offsets 128..256)
    pub spill_frame_ptr: *mut u64,    // 8B   (offset 256)
    pub spill_frame_cap: u32,         // 4B
    pub save_skipped_len: u32,        // 4B
    pub reductions_total: AtomicU64,  // 8B   (AtomicU64 so `process:info` reads lock-free!)
    pub max_mailbox_len: AtomicU32,   // 4B
    pub recv_mark_cursor: u16,        // 2B
    pub recv_mark_mask: u8,           // 1B
    pub _pad4: u8,                    // 1B
    pub recv_marks: [RecvMark; 2],    // 32B  (offsets 288..320)
}

/// 320-byte (5 × 64B cache lines) cache-isolated Process Control Block (PCB).
/// Every cross-core vs single-worker boundary is modeled via `Atomic*` and `UnsafeCell` so
/// `&ProcessSlot` is 100% sound under Rust's aliasing rules without `&T -> &mut T` casts.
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
    pub call_epoch: AtomicU64,              // 8B: [seq:62 | state:2] 4-state sync reply guard
    pub fast_reply: UnsafeCell<[u64; 3]>,   // 24B: <=24B fast reply buffer (guarded by `Writing`)

    // === Cache Line 1 (Bytes 64..128): Consumer-Exclusive Cursors (56B) + Lazy `cold` Ptr (8B) ===
    pub consumer: UnsafeCell<ConsumerZone>, // 56B (Bytes 64..120)
    pub cold: AtomicPtr<ProcessCold>,       // 8B  (Bytes 120..128; null = 0 extra heap bytes)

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
            (*slot_ptr).cold = AtomicPtr::new(COLD_SEALED);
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

    #[inline(always)]
    pub fn reductions_total_relaxed(&self) -> u64 {
        unsafe { (*self.frame.get()).reductions_total.load(Ordering::Relaxed) }
    }

    #[inline(always)]
    pub fn max_mailbox_len_relaxed(&self) -> u32 {
        unsafe { (*self.frame.get()).max_mailbox_len.load(Ordering::Relaxed) }
    }

    #[inline(always)]
    pub fn save_skipped_len_relaxed(&self) -> u32 {
        unsafe { (*self.frame.get()).save_skipped_len }
    }

    /// Return `&ProcessCold` if already allocated (without allocating).
    #[inline]
    pub fn cold_opt(&self) -> Option<&ProcessCold> {
        let p = self.cold.load(Ordering::Acquire);
        if p.is_null() || p == COLD_SEALED {
            None
        } else {
            Some(unsafe { &*p })
        }
    }

    /// Lazily materialize `ProcessCold` on demand via lock-free `compare_exchange`.
    /// Returns `None` if the slot has already been sealed/reaped (`COLD_SEALED`).
    #[inline]
    pub fn get_or_init_cold(&self) -> Option<&ProcessCold> {
        let cur = self.cold.load(Ordering::Acquire);
        if cur == COLD_SEALED {
            return None;
        }
        if !cur.is_null() {
            return Some(unsafe { &*cur });
        }
        let fresh = Box::into_raw(Box::new(ProcessCold::new()));
        match self
            .cold
            .compare_exchange(ptr::null_mut(), fresh, Ordering::AcqRel, Ordering::Acquire)
        {
            Ok(_) => Some(unsafe { &*fresh }),
            Err(actual) => {
                unsafe { drop(Box::from_raw(fresh)) };
                if actual == COLD_SEALED || actual.is_null() {
                    None
                } else {
                    Some(unsafe { &*actual })
                }
            }
        }
    }

    /// Seal and detach `Box<ProcessCold>` during `STATE_EXITING` reaping.
    ///
    /// # Safety
    /// Caller must hold exclusive `STATE_EXITING` reaper ownership AND bump `generation` to even
    /// before dropping the returned `Box<ProcessCold>` so no concurrent `&ProcessCold` reader remains.
    #[inline]
    pub unsafe fn take_and_seal_cold(&self) -> Option<Box<ProcessCold>> {
        let prev = self.cold.swap(COLD_SEALED, Ordering::AcqRel);
        if prev.is_null() || prev == COLD_SEALED {
            None
        } else {
            Some(unsafe { Box::from_raw(prev) })
        }
    }

    /// Prepare a free slot for a newly spawned process, advancing its odd live generation
    /// and resetting its embedded Vyukov `mailbox_stub`.
    ///
    /// # Safety
    /// Caller must hold exclusive allocation ownership of this free slot from `ProcessTable`.
    #[inline]
    pub unsafe fn activate_for_spawn(
        &self,
        home_worker: u16,
        initial_flags: u32,
        cold: Option<Box<ProcessCold>>,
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

        let prev_call_seq = self.call_epoch.load(Ordering::Relaxed) >> 2;
        self.call_epoch
            .store((prev_call_seq.wrapping_add(1)) << 2, Ordering::Relaxed);

        let cold_ptr = cold.map_or(ptr::null_mut(), Box::into_raw);
        self.cold.store(cold_ptr, Ordering::Relaxed);

        let cz = unsafe { self.consumer_mut() };
        cz.mailbox_tail = stub;
        cz.save_cursor = stub;
        cz.save_prev = stub;
        cz.active_wait_timer = 0;
        cz.timer_epoch = cz.timer_epoch.wrapping_add(1);
        cz.resume_state = 0;
        cz.resume_fn = None;
        cz.code_epoch = 0;

        let fz = unsafe { self.frame_mut() };
        fz.inline_frame = [0; 16];
        fz.spill_frame_ptr = ptr::null_mut();
        fz.spill_frame_cap = 0;
        fz.save_skipped_len = 0;
        fz.reductions_total.store(0, Ordering::Relaxed);
        fz.max_mailbox_len.store(0, Ordering::Relaxed);
        fz.recv_mark_cursor = 0;
        fz.recv_mark_mask = 0;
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

    /// Wait-free producer push into this process's unified MPSC mailbox.
    #[inline]
    pub fn push_envelope(&self, env: Envelope) -> Result<u32, Envelope> {
        let f = self.flags.load(Ordering::Acquire);
        let st = f & STATE_MASK;
        if st == STATE_FREE || st == STATE_EXITING || (f & FLAG_EXITING) != 0 {
            return Err(env);
        }

        let node = alloc_msg_node(env);
        let hdr = unsafe { &raw mut (*node).header };
        let prev = self.mailbox_head.swap(hdr, Ordering::AcqRel);
        if prev == CLOSED_PTR {
            return Err(unsafe { self.abort_closed_push(node) });
        }
        unsafe { (*prev).next.store(hdr, Ordering::Release) };
        let qlen = self.approx_qlen.fetch_add(1, Ordering::Relaxed) + 1;
        Ok(qlen)
    }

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
        let fz = unsafe { self.frame_mut() };
        let slot_idx = (fz.recv_mark_cursor as usize) & 1;
        fz.recv_marks[slot_idx] = RecvMark {
            ref_id,
            prev_node: head_snapshot,
        };
        fz.recv_mark_mask |= 1u8 << slot_idx;
        fz.recv_mark_cursor = (fz.recv_mark_cursor.wrapping_add(1)) & 1;
    }

    #[inline]
    unsafe fn fixup_marks_on_node_retire(
        &self,
        retired: *mut MsgHeader,
        replacement: *mut MsgHeader,
    ) {
        let fz = unsafe { self.frame_mut() };
        let mask = fz.recv_mark_mask;
        if mask == 0 {
            return;
        }
        if (mask & 1) != 0 && fz.recv_marks[0].prev_node == retired {
            fz.recv_marks[0].prev_node = replacement;
        }
        if (mask & 2) != 0 && fz.recv_marks[1].prev_node == retired {
            fz.recv_marks[1].prev_node = replacement;
        }
    }

    #[inline]
    pub unsafe fn clear_recv_mark(&self, ref_id: u64) {
        let fz = unsafe { self.frame_mut() };
        if (fz.recv_mark_mask & 1) != 0 && fz.recv_marks[0].ref_id == ref_id {
            fz.recv_mark_mask &= !1;
        }
        if (fz.recv_mark_mask & 2) != 0 && fz.recv_marks[1].ref_id == ref_id {
            fz.recv_mark_mask &= !2;
        }
    }

    #[inline(always)]
    pub unsafe fn reset_save_cursor(&self) {
        let cz = unsafe { self.consumer_mut() };
        let fz = unsafe { self.frame_mut() };
        cz.save_prev = cz.mailbox_tail;
        cz.save_cursor = cz.mailbox_tail;
        fz.save_skipped_len = 0;
    }

    /// Fast sequential pop from the front of the mailbox (`gen_server` & head-matching `receive`).
    ///
    /// # Safety
    /// Caller must hold exclusive consumer ownership (`STATE_RUNNING`).
    #[inline]
    pub unsafe fn pop_front_envelope(&self) -> Option<Envelope> {
        let stub = self.stub_ptr();
        let cz = unsafe { self.consumer_mut() };
        let fz = unsafe { self.frame_mut() };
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
            fz.save_skipped_len = 0;

            if next == stub {
                continue;
            }
            self.approx_qlen.fetch_sub(1, Ordering::Relaxed);
            let data_node = next.cast::<MsgNode>();
            let env = unsafe { (*data_node).env.assume_init_read() };
            if env.kind == u8::MAX {
                // Skip tombstone sentinel left by a previous tail-end selective match.
                continue;
            }
            return Some(env);
        }
    }

    /// Selective `receive` scan with `save_prev` O(1) splicing, 2-slot `recv_marks` bookmark
    /// jump, and `1` reduction charged per `16` skipped messages.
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
        let cz = unsafe { self.consumer_mut() };
        let fz = unsafe { self.frame_mut() };

        if let Some(target_ref) = mark_ref {
            if cz.save_cursor == cz.mailbox_tail && fz.recv_mark_mask != 0 {
                for slot_idx in 0..2 {
                    if (fz.recv_mark_mask & (1 << slot_idx)) != 0
                        && fz.recv_marks[slot_idx].ref_id == target_ref
                    {
                        let jump_prev = fz.recv_marks[slot_idx].prev_node;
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

            if matcher(env_ref) {
                if let Some(r) = mark_ref {
                    unsafe { self.clear_recv_mark(r) };
                }
                self.approx_qlen.fetch_sub(1, Ordering::Relaxed);

                if prev == cz.mailbox_tail {
                    let env = unsafe { (*data_node).env.assume_init_read() };
                    unsafe { self.fixup_marks_on_node_retire(prev, cand) };
                    if prev == stub {
                        self.flags.fetch_and(!FLAG_STUB_LINKED, Ordering::Relaxed);
                    } else {
                        unsafe { recycle_empty_msg_node(prev.cast::<MsgNode>()) };
                    }
                    cz.mailbox_tail = cand;
                    unsafe { self.reset_save_cursor() };
                    return ScanOutcome::Matched(env);
                }

                let after_cand = unsafe { (*cand).next.load(Ordering::Acquire) };
                if !after_cand.is_null() {
                    let env = unsafe { (*data_node).env.assume_init_read() };
                    unsafe {
                        self.fixup_marks_on_node_retire(cand, prev);
                        (*prev).next.store(after_cand, Ordering::Relaxed);
                        recycle_empty_msg_node(data_node);
                        self.reset_save_cursor();
                    }
                    return ScanOutcome::Matched(env);
                }

                // Tail-end extraction: link `stub` if currently unlinked, or convert `cand` into a
                // zero-allocation tombstone sentinel until the next message links past it.
                if (self.flags.load(Ordering::Relaxed) & FLAG_STUB_LINKED) == 0 {
                    self.mailbox_stub
                        .next
                        .store(ptr::null_mut(), Ordering::Relaxed);
                    self.flags.fetch_or(FLAG_STUB_LINKED, Ordering::Relaxed);
                    let old_head = self.mailbox_head.swap(stub, Ordering::AcqRel);
                    if old_head != CLOSED_PTR {
                        unsafe { (*old_head).next.store(stub, Ordering::Release) };
                    }
                }
                let mut next_published = unsafe { (*cand).next.load(Ordering::Acquire) };
                let mut spins = 0u32;
                while next_published.is_null() && spins < 128 {
                    std::hint::spin_loop();
                    spins += 1;
                    next_published = unsafe { (*cand).next.load(Ordering::Acquire) };
                }
                if !next_published.is_null() {
                    let env = unsafe { (*data_node).env.assume_init_read() };
                    unsafe {
                        self.fixup_marks_on_node_retire(cand, prev);
                        (*prev).next.store(next_published, Ordering::Relaxed);
                        recycle_empty_msg_node(data_node);
                        self.reset_save_cursor();
                    }
                    return ScanOutcome::Matched(env);
                }

                let env = unsafe { (*data_node).env.assume_init_read() };
                unsafe {
                    (*data_node).env.write(Envelope {
                        kind: u8::MAX,
                        inline_len: 0,
                        variant_tag: 0,
                        type_tag_id: 0,
                        sender_or_mref: 0,
                        reply_token: 0,
                        payload: [0; 40],
                    });
                    self.reset_save_cursor();
                }
                return ScanOutcome::Matched(env);
            }

            cz.save_prev = cand;
            cz.save_cursor = cand;
            fz.save_skipped_len = fz.save_skipped_len.saturating_add(1);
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
            if fz.recv_mark_mask != 0 {
                for slot_idx in 0..2 {
                    if (fz.recv_mark_mask & (1 << slot_idx)) != 0
                        && fz.recv_marks[slot_idx].ref_id == target_ref
                    {
                        let jump_prev = fz.recv_marks[slot_idx].prev_node;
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
    /// any passed `mailbox_stub` or interior tombstone nodes.
    ///
    /// # Safety
    /// Caller must hold exclusive consumer ownership (`STATE_RUNNING`).
    #[inline]
    pub unsafe fn cursor_peek(&self) -> Option<&Envelope> {
        let stub = self.stub_ptr();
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
        self.approx_qlen.fetch_sub(1, Ordering::Relaxed);

        if prev == cz.mailbox_tail {
            let env = unsafe { (*data_node).env.assume_init_read() };
            unsafe { self.fixup_marks_on_node_retire(prev, cand) };
            if prev == stub {
                self.flags.fetch_and(!FLAG_STUB_LINKED, Ordering::Relaxed);
            } else {
                unsafe { recycle_empty_msg_node(prev.cast::<MsgNode>()) };
            }
            cz.mailbox_tail = cand;
            unsafe { self.reset_save_cursor() };
            return Some(env);
        }

        let after_cand = unsafe { (*cand).next.load(Ordering::Acquire) };
        if !after_cand.is_null() {
            let env = unsafe { (*data_node).env.assume_init_read() };
            unsafe {
                self.fixup_marks_on_node_retire(cand, prev);
                (*prev).next.store(after_cand, Ordering::Relaxed);
                recycle_empty_msg_node(data_node);
                self.reset_save_cursor();
            }
            return Some(env);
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
        }
        let mut next_published = unsafe { (*cand).next.load(Ordering::Acquire) };
        let mut spins = 0u32;
        while next_published.is_null() && spins < 128 {
            std::hint::spin_loop();
            spins += 1;
            next_published = unsafe { (*cand).next.load(Ordering::Acquire) };
        }
        if !next_published.is_null() {
            let env = unsafe { (*data_node).env.assume_init_read() };
            unsafe {
                self.fixup_marks_on_node_retire(cand, prev);
                (*prev).next.store(next_published, Ordering::Relaxed);
                recycle_empty_msg_node(data_node);
                self.reset_save_cursor();
            }
            return Some(env);
        }

        let env = unsafe { (*data_node).env.assume_init_read() };
        unsafe {
            (*data_node).env.write(Envelope {
                kind: u8::MAX,
                inline_len: 0,
                variant_tag: 0,
                type_tag_id: 0,
                sender_or_mref: 0,
                reply_token: 0,
                payload: [0; 40],
            });
            self.reset_save_cursor();
        }
        Some(env)
    }

    /// Advance `save_prev` past the current unmatched candidate envelope.
    ///
    /// # Safety
    /// Caller must hold exclusive consumer ownership (`STATE_RUNNING`).
    #[inline]
    pub unsafe fn cursor_skip(&self) -> u32 {
        let stub = self.stub_ptr();
        let cz = unsafe { self.consumer_mut() };
        let fz = unsafe { self.frame_mut() };
        let prev = cz.save_prev;
        let cand = unsafe { (*prev).next.load(Ordering::Acquire) };
        if !cand.is_null() && cand != stub {
            cz.save_prev = cand;
            cz.save_cursor = cand;
            fz.save_skipped_len = fz.save_skipped_len.saturating_add(1);
        }
        fz.save_skipped_len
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
        let fz = unsafe { self.frame_mut() };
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
            fz.save_skipped_len = 0;
        }
    }

    /// Flush all pending `SysDown` envelopes matching `mref_raw` (`demonitor(mref, flush: true)`).
    ///
    /// # Safety
    /// Caller must hold exclusive consumer ownership (`STATE_RUNNING`).
    pub unsafe fn flush_monitor_down(&self, mref_raw: u64) -> usize {
        let cz = unsafe { self.consumer_mut() };
        let fz = unsafe { self.frame_mut() };
        let saved_prev = cz.save_prev;
        let saved_cur = cz.save_cursor;
        let saved_skip = fz.save_skipped_len;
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
            fz.save_skipped_len = saved_skip;
        }
        flushed
    }

    // === 4-State `gen_server:call` Fast Sync-Reply Slot ===

    #[inline(always)]
    pub unsafe fn arm_call_waiting(&self) -> u64 {
        let mut cur = self.call_epoch.load(Ordering::Relaxed);
        if (cur & CALL_STATE_MASK) != CALL_IDLE {
            unsafe { self.cleanup_stale_fast_reply() };
            cur = self.call_epoch.load(Ordering::Relaxed);
        }
        let next_seq = (cur >> 2).wrapping_add(1).max(1);
        self.call_epoch
            .store((next_seq << 2) | CALL_WAITING, Ordering::Release);
        next_seq
    }

    pub fn try_write_fast_reply<R: Send + 'static>(
        &self,
        reply_token: u64,
        val: R,
    ) -> Result<bool, R> {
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

    pub unsafe fn cleanup_stale_fast_reply(&self) {
        loop {
            let cur = self.call_epoch.load(Ordering::Acquire);
            let st = cur & CALL_STATE_MASK;
            let seq = cur >> 2;
            match st {
                CALL_IDLE => return,
                CALL_WAITING => {
                    if self
                        .call_epoch
                        .compare_exchange(
                            cur,
                            (seq.wrapping_add(1)) << 2,
                            Ordering::AcqRel,
                            Ordering::Acquire,
                        )
                        .is_ok()
                    {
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
                        .store((seq.wrapping_add(1)) << 2, Ordering::Release);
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
        if let Some(cold) = self.cold_opt() {
            let g = cold.lock();
            if let Some(drop_map) = g.static_drop_map {
                if let Some(entries) = drop_map.get(cz.resume_state as usize) {
                    for &(slot_idx, drop_fn) in *entries {
                        if (slot_idx as usize) < 16 {
                            unsafe { drop_fn(&raw mut fz.inline_frame[slot_idx as usize]) };
                        } else if !fz.spill_frame_ptr.is_null()
                            && ((slot_idx as usize) - 16) < (fz.spill_frame_cap as usize)
                        {
                            unsafe {
                                drop_fn(fz.spill_frame_ptr.add((slot_idx as usize) - 16));
                            }
                        }
                    }
                }
            }
        }

        if !fz.spill_frame_ptr.is_null() && fz.spill_frame_cap > 0 {
            let layout = std::alloc::Layout::array::<u64>(fz.spill_frame_cap as usize).unwrap();
            unsafe { std::alloc::dealloc(fz.spill_frame_ptr.cast::<u8>(), layout) };
            fz.spill_frame_ptr = ptr::null_mut();
            fz.spill_frame_cap = 0;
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
        self.approx_qlen.store(0, Ordering::Relaxed);
    }

    pub unsafe fn hibernate_shrink(&self) {
        unsafe { self.restub_if_drained() };
        let cz = unsafe { self.consumer_mut() };
        let fz = unsafe { self.frame_mut() };
        if !fz.spill_frame_ptr.is_null() && fz.spill_frame_cap > 0 && cz.resume_state == 0 {
            let layout = std::alloc::Layout::array::<u64>(fz.spill_frame_cap as usize).unwrap();
            unsafe { std::alloc::dealloc(fz.spill_frame_ptr.cast::<u8>(), layout) };
            fz.spill_frame_ptr = ptr::null_mut();
            fz.spill_frame_cap = 0;
        }
    }
}
