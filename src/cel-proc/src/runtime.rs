//! Per-Worker `4000 Reductions` fair scheduler, dual `HierarchicalWheel` engine (`recv_wheel` 32B/node
//! zero-lock with full 64-bit `TimerHandle` + `biz_wheel` 96B/node fine-locked), `u32` dual-priority
//! queues (`HIGH_RUNQ_BURST_LIMIT = 8` anti-starvation) + 2-hop shared-budget `next_slot`, zero-heap
//! inline-frame trampoline, OTP `gen_server:call` mid-call crash monitor, and decentralized signal engine.

use crate::envelope::{Envelope, EnvelopeKind};
use crate::gen_server::{CallError, From, GenServer, GenServerMachine};
use crate::pcb::{
    lock_two_cold, OwnedResource, ProcessSlot, ScanOutcome, StepOutcome, CALL_READY,
    CALL_STATE_MASK, CALL_WAITING, FLAG_EXITING, FLAG_GEN_SERVER, FLAG_KILLED, FLAG_NOTIFIED,
    FLAG_SCHEDULED, FLAG_SYS_PRIO, FLAG_TIMEOUT_FIRED, FLAG_TRAP_EXIT, STATE_EXITING, STATE_FREE,
    STATE_MASK, STATE_RUNNABLE, STATE_RUNNING, STATE_WAITING,
};
use crate::pid::{
    ExitReason, MonitorRef, Pid, Timeout, TimerRef, TypedPid, GEN_MASK, TIMEOUT_INFINITY,
};
use crate::table::{AtomPidTable, ProcessGroups, ProcessTable};
use cel_scheduler::IdlePollHook;
use cel_timer::wheel::{HierarchicalWheel, TimerHandle};
use crossbeam_deque::{Injector, Steal, Stealer, Worker};
use std::cell::Cell;
use std::mem::{align_of, size_of};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle, Thread};
use std::time::{Duration, Instant};

pub const CONTEXT_REDS: i64 = 4000;
pub const MAX_NEXT_HOPS: u8 = 16;
const MAX_SOLO_NEXT_HOPS: u8 = 64;
/// Maximum consecutive `high_runq` / `signal_chunks` dispatches before forcing a `normal_runq` turn + wheel tick.
pub const HIGH_RUNQ_BURST_LIMIT: u8 = 8;
const INLINE_SIGNAL_FANOUT_LIMIT: usize = 16;
const SIGNAL_CHUNK_SIZE: usize = 256;
const BIZ_FIRE_BATCH: usize = 128;
const WHEEL_TICK_REDS: i64 = 16_000;
const WHEEL_TICK_INTERVAL: Duration = Duration::from_micros(200);
/// Restub drained mailboxes immediately above `4,096` live processes (100K/1M scale -> 0 idle heap nodes);
/// below `4,096` live processes (`< 320 KiB` total across VM), skip per-hop restub CAS to halve Line 0 swaps!
const RESTUB_LIVE_WATERMARK: usize = 4_096;

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct RecvWait {
    pub slot: u32,
    pub epoch: u32,
}

#[repr(C)]
pub struct BizTimer {
    pub target_pid: u64,
    pub env: Envelope,
}

#[repr(align(64))]
struct CachePadded<T>(T);

struct BizWheelShard {
    wheel: Mutex<HierarchicalWheel<BizTimer>>,
    count: AtomicUsize,
}

enum SignalItem {
    LinkExit {
        target: Pid,
        reason: ExitReason,
    },
    MonitorDown {
        mref: MonitorRef,
        observer: Pid,
        reason: ExitReason,
    },
}

struct SignalChunk {
    from: Pid,
    items: Vec<SignalItem>,
}

#[derive(Clone, Debug)]
pub struct ProcConfig {
    pub workers: usize,
    pub max_processes: usize,
    pub max_biz_timers: usize,
    pub save_queue_warn_threshold: u32,
}

impl Default for ProcConfig {
    fn default() -> Self {
        let cpus = thread::available_parallelism().map_or(2, |n| n.get());
        Self {
            workers: cpus,
            max_processes: 2_000_000,
            max_biz_timers: 2_000_000,
            save_queue_warn_threshold: 4_096,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProcError {
    ProcessLimitReached,
    TimerLimitReached,
    DeadlineOverflow,
    Stopped,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProcessInfo {
    pub pid: Pid,
    pub state: u32,
    pub trap_exit: bool,
    pub approx_qlen: u32,
    pub approx_qbytes_kib: u32,
    pub reductions_total: u64,
    pub home_worker: u16,
    pub save_skipped_len: u32,
    pub heap_bytes: usize,
}

struct WorkerRemoteQueues {
    ext_high: Injector<u32>,
    ext_normal: Injector<u32>,
    /// Carries full 64-bit `TimerHandle` (`[wheel_gen:32 | wheel_slot:32]`) to eliminate ABA wrong-timer deletion!
    remote_cancels: Injector<TimerHandle>,
    signal_chunks: Injector<SignalChunk>,
}

struct SharedRuntime {
    config: ProcConfig,
    table: ProcessTable,
    atoms: AtomPidTable,
    groups: ProcessGroups,
    stopped: AtomicBool,
    next_ref: AtomicU64,
    next_affinity: AtomicUsize,
    biz_timer_total: AtomicUsize,
    biz_wheels: Box<[CachePadded<BizWheelShard>]>,
    remote_queues: Box<[CachePadded<WorkerRemoteQueues>]>,
    high_stealers: OnceLock<Vec<Stealer<u32>>>,
    normal_stealers: OnceLock<Vec<Stealer<u32>>>,
    threads: OnceLock<Vec<Thread>>,
    parked_count: CachePadded<AtomicUsize>,
    idle_bits: CachePadded<Box<[AtomicUsize]>>,
    has_io_hook: AtomicBool,
    io_hook_version: AtomicU64,
    io_hook: Mutex<Option<std::sync::Weak<dyn IdlePollHook>>>,
    engine_ctx: std::sync::atomic::AtomicPtr<()>,
}

const MAX_DIRECT_STEP_DEPTH: u8 = 4;

type NextSlotItem = (u32, i64, u8);

#[derive(Default)]
struct LocalSchedSlots {
    next: Option<NextSlotItem>,
    lookahead: Option<u32>,
    local_io: std::collections::VecDeque<u32>,
}

#[inline(always)]
fn prefetch_pcb_slot(table: &ProcessTable, slot_idx: u32) {
    #[cfg(target_arch = "x86_64")]
    if let Some(slot) = table.slot_by_index(slot_idx) {
        let base = (slot as *const ProcessSlot).cast::<i8>();
        unsafe {
            core::arch::x86_64::_mm_prefetch(base, core::arch::x86_64::_MM_HINT_T0);
            core::arch::x86_64::_mm_prefetch(base.add(64), core::arch::x86_64::_MM_HINT_T0);
            core::arch::x86_64::_mm_prefetch(base.add(128), core::arch::x86_64::_MM_HINT_T0);
        }
    }
    #[cfg(not(target_arch = "x86_64"))]
    let _ = (table, slot_idx);
}

type ActiveWorkerCtx = (
    usize,
    usize,
    *mut LocalSchedSlots,
    *const Worker<u32>,
    *const Worker<u32>,
    *mut HierarchicalWheel<RecvWait>,
);

thread_local! {
    static ACTIVE_IO_POLL: Cell<bool> = const { Cell::new(false) };
}

struct IoPollScopeGuard;
impl IoPollScopeGuard {
    #[inline]
    fn enter() -> Self {
        let _ = ACTIVE_IO_POLL.try_with(|c| c.set(true));
        Self
    }
}
impl Drop for IoPollScopeGuard {
    #[inline]
    fn drop(&mut self) {
        let _ = ACTIVE_IO_POLL.try_with(|c| c.set(false));
    }
}

thread_local! {
    static ACTIVE_PROC_WORKER: Cell<Option<ActiveWorkerCtx>> = const { Cell::new(None) };
    /// Bit 0 = currently inside `step_fn`; bits 1..9 = `cur_chain_hops: u8`.
    static ACTIVE_STEP_HOPS: Cell<u16> = const { Cell::new(0) };
    static WORKER_CACHED_NOW: Cell<Option<Instant>> = const { Cell::new(None) };
    static LAST_STEP_OUTCOME: Cell<Option<StepOutcome>> = const { Cell::new(None) };
    static DIRECT_STEP_DEPTH: Cell<u8> = const { Cell::new(0) };
    static INLINE_CALL_WAITER: Cell<Option<(u64, u64)>> = const { Cell::new(None) };
}

struct DirectStepGuard {
    prev_depth: u8,
    prev_waiter: Option<(u64, u64)>,
    prev_outcome: Option<StepOutcome>,
}

impl Drop for DirectStepGuard {
    #[inline]
    fn drop(&mut self) {
        let _ = DIRECT_STEP_DEPTH.try_with(|c| c.set(self.prev_depth));
        let _ = INLINE_CALL_WAITER.try_with(|c| c.set(self.prev_waiter));
        let prev = self.prev_outcome.take();
        let _ = LAST_STEP_OUTCOME.try_with(|c| c.set(prev));
    }
}

/// Fast worker-cached monotonic timestamp (refreshed at least every 8 scheduler steps and on
/// every wheel/idle transition; falls back to `Instant::now()` outside worker threads).
#[inline(always)]
pub fn approx_now() -> Instant {
    WORKER_CACHED_NOW
        .try_with(|c| c.get())
        .ok()
        .flatten()
        .unwrap_or_else(Instant::now)
}

impl SharedRuntime {
    #[inline(always)]
    fn worker_count(&self) -> usize {
        self.config.workers
    }

    #[inline(always)]
    fn pick_worker_hint(&self) -> usize {
        let self_id = (self as *const Self) as usize;
        if ACTIVE_STEP_HOPS.try_with(|c| c.get()).unwrap_or(0) != 0 {
            if let Ok(Some((id, w_idx, ..))) = ACTIVE_PROC_WORKER.try_with(|c| c.get()) {
                if id == self_id {
                    return w_idx;
                }
            }
        }
        self.next_affinity.fetch_add(1, Ordering::Relaxed) % self.worker_count()
    }

    fn wake_worker(&self, worker_idx: usize) {
        if self.parked_count.0.load(Ordering::SeqCst) == 0 {
            return;
        }
        let Some(threads) = self.threads.get() else {
            return;
        };
        if worker_idx >= threads.len() {
            return;
        }
        let bpw = usize::BITS as usize;
        let word = &self.idle_bits.0[worker_idx / bpw];
        let mask = 1usize << (worker_idx % bpw);
        let prev = word.fetch_and(!mask, Ordering::SeqCst);
        if (prev & mask) != 0 {
            self.parked_count.0.fetch_sub(1, Ordering::SeqCst);
            if self.has_io_hook.load(Ordering::Acquire) {
                if let Some(weak) = self.io_hook.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
                    if let Some(h) = weak.upgrade() {
                        h.wake_worker(worker_idx);
                    }
                }
            }
            threads[worker_idx].unpark();
        }
    }

    fn wake_any_preferred(&self, preferred: usize) {
        if self.parked_count.0.load(Ordering::SeqCst) == 0 {
            return;
        }
        let n = self.worker_count();
        for off in 0..n {
            let w = (preferred + off) % n;
            let bpw = usize::BITS as usize;
            let mask = 1usize << (w % bpw);
            if (self.idle_bits.0[w / bpw].load(Ordering::Relaxed) & mask) != 0 {
                self.wake_worker(w);
                return;
            }
        }
    }

    #[inline]
    fn schedule_claimed_slot(
        &self,
        slot_index: u32,
        slot: &ProcessSlot,
        high_prio: bool,
        allow_next_slot_reds: Option<i64>,
    ) {
        let self_id = (self as *const Self) as usize;
        let home = (slot.home_worker.load(Ordering::Relaxed) as usize) % self.worker_count();

        let step_hops = ACTIVE_STEP_HOPS.try_with(|c| c.get()).unwrap_or(0);
        if (step_hops & 1) != 0 {
            if let Ok(Some((id, w_idx, next_ptr, norm_ptr, high_ptr, _wheel_ptr))) =
                ACTIVE_PROC_WORKER.try_with(|c| c.get())
            {
                let chain_hops = (step_hops >> 1) as u8;
                if id == self_id {
                let route_remote_caller = home != w_idx
                    && (slot.call_epoch.load(Ordering::Relaxed) & CALL_STATE_MASK) == CALL_READY;
                if !route_remote_caller {
                    if !high_prio {
                        if let Some(rem_reds) = allow_next_slot_reds {
                            if rem_reds > 64 {
                                let sched_slots = unsafe { &mut *next_ptr };
                                let norm_empty = sched_slots.lookahead.is_none()
                                    && unsafe { (*norm_ptr).is_empty() }
                                    && self.remote_queues[w_idx].0.ext_normal.is_empty();
                                let hop_cap = if norm_empty {
                                    MAX_SOLO_NEXT_HOPS
                                } else {
                                    MAX_NEXT_HOPS
                                };
                                if chain_hops < hop_cap && sched_slots.next.is_none() {
                                    sched_slots.next = Some((slot_index, rem_reds, chain_hops + 1));
                                    return;
                                }
                            }
                        }
                    }
                    let had_pending_work = high_prio
                        || unsafe {
                            (*next_ptr).next.is_some()
                                || (*next_ptr).lookahead.is_some()
                                || !(*norm_ptr).is_empty()
                                || !(*high_ptr).is_empty()
                        };
                    if high_prio {
                        unsafe { (*high_ptr).push(slot_index) };
                    } else {
                        unsafe { (*norm_ptr).push(slot_index) };
                    }
                    if had_pending_work
                        && self.worker_count() > 1
                        && self.parked_count.0.load(Ordering::Relaxed) > 0
                    {
                        std::sync::atomic::fence(Ordering::SeqCst);
                        self.wake_any_preferred((w_idx + 1) % self.worker_count());
                    }
                    return;
                }
                slot.sched_hops.store(0, Ordering::Relaxed);
                if high_prio {
                    self.remote_queues[home].0.ext_high.push(slot_index);
                } else {
                    self.remote_queues[home].0.ext_normal.push(slot_index);
                }
                if self.parked_count.0.load(Ordering::Relaxed) > 0 {
                    std::sync::atomic::fence(Ordering::SeqCst);
                    self.wake_any_preferred(home);
                }
                return;
                }
            }
        }

        if ACTIVE_IO_POLL.try_with(|c| c.get()).unwrap_or(false) {
            if let Ok(Some((id, _w_idx, next_ptr, _norm_ptr, high_ptr, _wheel_ptr))) =
                ACTIVE_PROC_WORKER.try_with(|c| c.get())
            {
                if id == self_id {
                    slot.sched_hops.store(0, Ordering::Relaxed);
                    if high_prio {
                        unsafe { (*high_ptr).push(slot_index) };
                    } else {
                        unsafe { (*next_ptr).local_io.push_back(slot_index) };
                    }
                    return;
                }
            }
        }

        slot.sched_hops.store(0, Ordering::Relaxed);
        if high_prio {
            self.remote_queues[home].0.ext_high.push(slot_index);
        } else {
            self.remote_queues[home].0.ext_normal.push(slot_index);
        }
        std::sync::atomic::fence(Ordering::SeqCst);
        self.wake_any_preferred(home);
    }

    #[inline(always)]
    fn try_claim_into_local_next_slot(
        &self,
        slot_index: u32,
        slot: &ProcessSlot,
        cur: u32,
        rem_reds: i64,
    ) -> Option<bool> {
        if rem_reds <= 64 || (cur & (FLAG_SYS_PRIO | FLAG_EXITING)) != 0 {
            return None;
        }
        let step_hops = ACTIVE_STEP_HOPS.try_with(|c| c.get()).unwrap_or(0);
        if (step_hops & 1) == 0 {
            return None;
        }
        let (id, w_idx, next_ptr, norm_ptr, _high_ptr, _wheel_ptr) =
            ACTIVE_PROC_WORKER.try_with(|c| c.get()).ok().flatten()?;
        if id != (self as *const Self) as usize {
            return None;
        }
        let home = (slot.home_worker.load(Ordering::Relaxed) as usize) % self.worker_count();
        if home != w_idx
            && (slot.call_epoch.load(Ordering::Relaxed) & CALL_STATE_MASK) == CALL_READY
        {
            return None;
        }
        let sched_slots = unsafe { &mut *next_ptr };
        if sched_slots.next.is_some() {
            return None;
        }
        let chain_hops = (step_hops >> 1) as u8;
        let norm_empty = sched_slots.lookahead.is_none()
            && unsafe { (*norm_ptr).is_empty() }
            && self.remote_queues[w_idx].0.ext_normal.is_empty();
        let hop_cap = if norm_empty {
            MAX_SOLO_NEXT_HOPS
        } else {
            MAX_NEXT_HOPS
        };
        if chain_hops >= hop_cap {
            return None;
        }
        let desired = (cur & !(STATE_MASK | FLAG_NOTIFIED)) | STATE_RUNNING | FLAG_SCHEDULED;
        match slot.flags.compare_exchange_weak(
            cur,
            desired,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => {
                sched_slots.next = Some((slot_index, rem_reds, chain_hops + 1));
                Some(true)
            }
            Err(_) => Some(false),
        }
    }

    #[inline]
    fn notify_slot(&self, slot_index: u32, slot: &ProcessSlot, allow_next_slot_reds: Option<i64>) {
        let mut cur = slot.flags.load(Ordering::Acquire);
        loop {
            let st = cur & STATE_MASK;
            if st == STATE_FREE || st == STATE_EXITING {
                return;
            }
            if (cur & FLAG_SCHEDULED) == 0 && st == STATE_WAITING {
                if let Some(rem_reds) = allow_next_slot_reds {
                    match self.try_claim_into_local_next_slot(slot_index, slot, cur, rem_reds) {
                        Some(true) => return,
                        Some(false) => {
                            cur = slot.flags.load(Ordering::Acquire);
                            continue;
                        }
                        None => {}
                    }
                }
                let desired = (cur & !STATE_MASK) | STATE_RUNNABLE | FLAG_SCHEDULED | FLAG_NOTIFIED;
                match slot.flags.compare_exchange_weak(
                    cur,
                    desired,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                ) {
                    Ok(_) => {
                        let high = (desired & (FLAG_SYS_PRIO | FLAG_EXITING)) != 0;
                        self.schedule_claimed_slot(slot_index, slot, high, allow_next_slot_reds);
                        return;
                    }
                    Err(actual) => cur = actual,
                }
            } else {
                if (cur & FLAG_NOTIFIED) != 0 {
                    return;
                }
                match slot.flags.compare_exchange_weak(
                    cur,
                    cur | FLAG_NOTIFIED,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                ) {
                    Ok(_) => return,
                    Err(actual) => cur = actual,
                }
            }
        }
    }

    fn trigger_force_exit(
        &self,
        slot_index: u32,
        slot: &ProcessSlot,
        expected_gen: u32,
        reason: ExitReason,
        is_kill: bool,
    ) {
        if (slot.generation.load(Ordering::Acquire) & GEN_MASK) != (expected_gen & GEN_MASK) {
            return;
        }
        if !is_kill {
            if let Some(cold) = slot.get_or_init_cold() {
                let mut g = cold.lock();
                if g.is_live_for(expected_gen) && g.exit_reason.is_none() {
                    g.exit_reason = Some(reason);
                }
            }
        }
        let extra = if is_kill {
            FLAG_EXITING | FLAG_KILLED | FLAG_NOTIFIED
        } else {
            FLAG_EXITING | FLAG_NOTIFIED
        };
        let mut cur = slot.flags.load(Ordering::Acquire);
        loop {
            if (slot.generation.load(Ordering::Acquire) & GEN_MASK) != (expected_gen & GEN_MASK) {
                return;
            }
            let st = cur & STATE_MASK;
            if st == STATE_FREE || st == STATE_EXITING {
                return;
            }
            if (cur & FLAG_SCHEDULED) == 0 && st == STATE_WAITING {
                let desired = (cur & !STATE_MASK) | STATE_RUNNABLE | FLAG_SCHEDULED | extra;
                match slot.flags.compare_exchange_weak(
                    cur,
                    desired,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                ) {
                    Ok(_) => {
                        self.schedule_claimed_slot(slot_index, slot, true, None);
                        return;
                    }
                    Err(actual) => cur = actual,
                }
            } else {
                if (cur & extra) == extra {
                    return;
                }
                match slot.flags.compare_exchange_weak(
                    cur,
                    cur | extra,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                ) {
                    Ok(_) => return,
                    Err(actual) => cur = actual,
                }
            }
        }
    }

    fn deliver_exit_signal(&self, from: Pid, target: Pid, reason: ExitReason, from_link: bool) {
        let Some(slot) = self.table.resolve(target) else {
            return;
        };
        let slot_idx = target.slot_index();
        let target_gen = target.generation();

        let mut target_parent = None;
        if let Some(cold) = slot.cold_opt() {
            let mut g = cold.lock();
            if !g.is_live_for(target_gen) {
                return;
            }
            target_parent = g.parent;
            if from_link {
                g.links.remove(from);
            }
        }

        if (slot.generation.load(Ordering::Acquire) & GEN_MASK) != target_gen {
            return;
        }

        if reason.is_untrappable_kill() {
            self.trigger_force_exit(slot_idx, slot, target_gen, ExitReason::Kill, true);
            return;
        }

        let flags = slot.flags.load(Ordering::Acquire);
        let trap_exit = (flags & FLAG_TRAP_EXIT) != 0;
        let is_gen_srv = (flags & FLAG_GEN_SERVER) != 0;

        // System signals (`SysControl::ParentShutdown`, `SysExit`) bypass `max_mailbox_len` unconditionally!
        if is_gen_srv && target_parent == Some(from) && reason.is_supervisor_shutdown() {
            let env = Envelope::sys_parent_shutdown(from, reason);
            if slot.push_envelope_for_gen(target_gen, 0, env).is_ok() {
                self.notify_slot(slot_idx, slot, None);
            }
        } else if trap_exit {
            let env = Envelope::sys_exit(from, reason);
            if slot.push_envelope_for_gen(target_gen, 0, env).is_ok() {
                self.notify_slot(slot_idx, slot, None);
            }
        } else if !reason.is_normal() {
            self.trigger_force_exit(slot_idx, slot, target_gen, reason, false);
        }
    }

    fn deliver_monitor_down(
        &self,
        mref: MonitorRef,
        observer: Pid,
        dead_pid: Pid,
        reason: ExitReason,
    ) {
        let Some(obs_slot) = self.table.resolve(observer) else {
            return;
        };
        let obs_gen = observer.generation();
        if let Some(cold) = obs_slot.cold_opt() {
            let mut g = cold.lock();
            if !g.is_live_for(obs_gen) {
                return;
            }
            if g.monitors_out.remove(mref.raw()).is_none() {
                return;
            }
        }
        let env = Envelope::sys_down(mref, dead_pid, reason);
        if obs_slot.push_envelope_for_gen(obs_gen, 0, env).is_ok() {
            self.notify_slot(observer.slot_index(), obs_slot, None);
        }
    }

    fn execute_signal_chunk(&self, chunk: SignalChunk) {
        for item in chunk.items {
            match item {
                SignalItem::LinkExit { target, reason } => {
                    self.deliver_exit_signal(chunk.from, target, reason, true);
                }
                SignalItem::MonitorDown {
                    mref,
                    observer,
                    reason,
                } => {
                    self.deliver_monitor_down(mref, observer, chunk.from, reason);
                }
            }
        }
    }
}

pub enum ReceivePoll<T> {
    Matched(T),
    TimedOut,
    YieldBudget,
    Park(u64),
}

pub enum CallPoll<R> {
    Ready(R),
    TimedOut,
    ServerExited(ExitReason),
    Park(u64),
}

pub struct ProcContext<'a> {
    shared: &'a SharedRuntime,
    worker_idx: usize,
    pid: Pid,
    slot: &'a ProcessSlot,
    initial_reds: i64,
    reds_left: i64,
    exit_override: Option<ExitReason>,
}

impl<'a> ProcContext<'a> {
    #[inline(always)]
    pub fn self_pid(&self) -> Pid {
        self.pid
    }

    #[inline(always)]
    pub fn worker_index(&self) -> usize {
        self.worker_idx
    }

    #[inline(always)]
    pub fn reds_left(&self) -> i64 {
        self.reds_left
    }

    #[inline(always)]
    pub fn reds_used(&self) -> i64 {
        (self.initial_reds - self.reds_left).max(1)
    }

    #[inline(always)]
    pub fn parent_pid(&self) -> Option<Pid> {
        let g_expected = self.pid.generation();
        self.slot.cold_opt().and_then(|c| {
            let g = c.lock();
            g.is_live_for(g_expected).then_some(g.parent).flatten()
        })
    }

    #[inline(always)]
    pub fn is_force_exiting(&self) -> bool {
        (self.slot.flags.load(Ordering::Relaxed) & FLAG_EXITING) != 0
    }

    #[inline(always)]
    pub fn has_active_peer_worker(&self) -> bool {
        let nw = self.shared.worker_count();
        nw > 1 && self.shared.parked_count.0.load(Ordering::Relaxed) + 1 < nw
    }

    #[inline(always)]
    pub fn is_in_direct_step(&self) -> bool {
        DIRECT_STEP_DEPTH.with(|c| c.get()) > 0
    }

    pub fn take_forced_exit_reason(&mut self) -> ExitReason {
        if let Some(r) = self.exit_override.take() {
            return r;
        }
        let f = self.slot.flags.load(Ordering::Acquire);
        if (f & FLAG_KILLED) != 0 {
            return ExitReason::Kill;
        }
        if let Some(cold) = self.slot.cold_opt() {
            let mut g = cold.lock();
            if let Some(r) = g.exit_reason.take() {
                return r;
            }
        }
        ExitReason::Killed
    }

    #[inline(always)]
    pub fn charge_reds(&mut self, cost: i64) -> bool {
        self.reds_left -= cost.max(0);
        self.reds_left > 0 && !self.is_force_exiting()
    }

    #[inline(always)]
    pub fn inline_frame_mut(&mut self) -> &mut [u64; 16] {
        unsafe { &mut self.slot.frame_mut().inline_frame }
    }

    #[inline]
    pub fn trap_exit(&mut self, enable: bool) -> bool {
        let prev = if enable {
            self.slot.flags.fetch_or(FLAG_TRAP_EXIT, Ordering::AcqRel)
        } else {
            self.slot.flags.fetch_and(!FLAG_TRAP_EXIT, Ordering::AcqRel)
        };
        (prev & FLAG_TRAP_EXIT) != 0
    }

    #[inline]
    pub fn set_max_mailbox_len(&mut self, max_len: u32) {
        unsafe {
            self.slot
                .frame_mut()
                .max_mailbox_len
                .store(max_len, Ordering::Relaxed);
        }
    }

    #[inline(always)]
    pub fn set_code_epoch(&mut self, epoch: u32) {
        unsafe {
            self.slot.consumer_mut().set_code_epoch(epoch);
        }
    }

    #[inline(always)]
    pub fn engine_context(&self) -> *mut () {
        self.shared.engine_ctx.load(Ordering::Acquire)
    }

    #[inline(always)]
    pub fn pcb_slot(&self) -> &ProcessSlot {
        self.slot
    }

    #[inline]
    pub fn make_ref(&mut self) -> u64 {
        let r = self.shared.next_ref.fetch_add(1, Ordering::Relaxed);
        unsafe { self.slot.set_recv_mark(r) };
        r
    }

    #[inline]
    pub fn send<T: Send + 'static>(&mut self, target: Pid, msg: T) {
        self.send_envelope_with_kib(target, 0, Envelope::user_info(self.pid, msg));
    }

    #[inline]
    pub fn send_envelope(&mut self, target: Pid, env: Envelope) {
        self.send_envelope_with_kib(target, 0, env);
    }

    #[inline]
    pub fn send_envelope_with_kib(&mut self, target: Pid, extra_kib: u32, env: Envelope) {
        let Some(dst_slot) = self.shared.table.resolve(target) else {
            self.reds_left -= 1;
            return;
        };
        let is_sys = env.is_system_signal();
        let target_gen = target.generation();
        match dst_slot.push_envelope_for_gen(target_gen, extra_kib, env) {
            Ok((qlen, qbytes_kib)) => {
                if !is_sys {
                    let max_len = dst_slot.max_mailbox_len_relaxed();
                    if max_len > 0 && qlen > max_len {
                        self.shared.trigger_force_exit(
                            target.slot_index(),
                            dst_slot,
                            target_gen,
                            ExitReason::MailboxOverflow,
                            false,
                        );
                        self.reds_left -= 64;
                        return;
                    }
                }
                let cost = (1 + ((qlen as i64) >> 6) + ((qbytes_kib as i64) >> 6)).min(64);
                self.reds_left -= cost;
                self.shared
                    .notify_slot(target.slot_index(), dst_slot, Some(self.reds_left));
            }
            Err(_dropped) => {
                self.reds_left -= 1;
            }
        }
    }

    #[inline]
    pub fn reply_to<R: Send + 'static>(&mut self, from: From<R>, val: R) -> bool {
        self.reds_left -= 1;
        reply_to_shared(self.shared, from, val, Some(self.reds_left))
    }

    #[inline]
    pub fn pop_front_envelope(&mut self) -> Option<Envelope> {
        unsafe { self.slot.pop_front_envelope() }
    }

    #[inline(always)]
    pub fn take_timeout_fired(&mut self) -> bool {
        if (self.slot.flags.load(Ordering::Relaxed) & FLAG_TIMEOUT_FIRED) == 0 {
            return false;
        }
        let prev = self
            .slot
            .flags
            .fetch_and(!FLAG_TIMEOUT_FIRED, Ordering::AcqRel);
        (prev & FLAG_TIMEOUT_FIRED) != 0
    }

    pub fn receive_selective<R>(
        &mut self,
        mark_ref: Option<u64>,
        timeout: Timeout,
        mut inspect: impl FnMut(&Envelope) -> bool,
        extract: impl FnOnce(Envelope) -> R,
    ) -> ReceivePoll<R> {
        match unsafe {
            self.slot
                .selective_receive_scan(mark_ref, &mut self.reds_left, &mut inspect)
        } {
            ScanOutcome::Matched(env) => {
                let _ = self.take_timeout_fired();
                ReceivePoll::Matched(extract(env))
            }
            ScanOutcome::BudgetExhausted => ReceivePoll::YieldBudget,
            ScanOutcome::NoMatch => match timeout {
                Timeout::Ms(0) => {
                    unsafe { self.slot.reset_save_cursor() };
                    let _ = self.take_timeout_fired();
                    ReceivePoll::TimedOut
                }
                Timeout::Infinity => {
                    let _ = self.take_timeout_fired();
                    ReceivePoll::Park(TIMEOUT_INFINITY)
                }
                Timeout::Ms(ms) => {
                    if self.take_timeout_fired() {
                        unsafe { self.slot.reset_save_cursor() };
                        ReceivePoll::TimedOut
                    } else {
                        ReceivePoll::Park(ms)
                    }
                }
            },
        }
    }

    /// Initiate a `gen_server:call` with full OTP crash monitoring:
    /// returns `Ok((reply_token, Option<MonitorRef>))` or `Err(ExitReason)` if `server` is dead or crashed inline.
    pub fn start_gen_call_monitored<Req: Send + 'static>(
        &mut self,
        server: Pid,
        variant_tag: u16,
        req: Req,
    ) -> Result<(u64, Option<MonitorRef>), ExitReason> {
        if server == self.pid {
            return Err(ExitReason::CallingSelf);
        }
        let dst = self.shared.table.resolve(server).ok_or(ExitReason::Noproc)?;
        let token = unsafe { self.slot.arm_call_waiting() };
        let env = Envelope::gen_call(self.pid, token, variant_tag, req);
        if dst
            .push_envelope_for_gen(server.generation(), 0, env)
            .is_err()
        {
            unsafe { self.slot.cleanup_stale_fast_reply() };
            return Err(ExitReason::Noproc);
        }
        self.reds_left -= 2;
        if let Some(inline_crash) = self.wake_or_step_call_target(server, dst, token) {
            if (self.slot.call_epoch.load(Ordering::Acquire) & CALL_STATE_MASK) != CALL_READY {
                unsafe { self.slot.cleanup_stale_fast_reply() };
                return Err(inline_crash);
            }
        }
        if (self.slot.call_epoch.load(Ordering::Acquire) & CALL_STATE_MASK) == CALL_READY {
            return Ok((token, None));
        }
        let mref = monitor_between(self.shared, self.pid, server);
        Ok((token, Some(mref)))
    }

    pub fn start_gen_call<Req: Send + 'static>(
        &mut self,
        server: Pid,
        variant_tag: u16,
        req: Req,
    ) -> Option<u64> {
        self.start_gen_call_monitored(server, variant_tag, req)
            .ok()
            .map(|(tok, _)| tok)
    }

    pub fn poll_gen_call_monitored<Resp: Send + 'static>(
        &mut self,
        reply_token: u64,
        call_monitor: &mut Option<MonitorRef>,
        timeout: Timeout,
    ) -> CallPoll<Resp> {
        if let Some(val) = unsafe { self.slot.try_take_fast_reply::<Resp>(reply_token) } {
            if let Some(mref) = call_monitor.take() {
                self.demonitor(mref, true);
            }
            let _ = self.take_timeout_fired();
            return CallPoll::Ready(val);
        }
        let mref_raw = call_monitor.map_or(0, |m| m.raw());
        let mut unlimited = self.reds_left.max(16);
        if let ScanOutcome::Matched(env) = unsafe {
            self.slot
                .selective_receive_scan(None, &mut unlimited, |e| {
                    (e.kind == (EnvelopeKind::GenReply as u8) && e.reply_token == reply_token)
                        || (mref_raw != 0
                            && e.kind == (EnvelopeKind::SysDown as u8)
                            && e.sender_or_mref == mref_raw)
                })
        } {
            if env.kind == (EnvelopeKind::SysDown as u8) {
                *call_monitor = None;
                if let Some(val) = unsafe { self.slot.try_take_fast_reply::<Resp>(reply_token) } {
                    let _ = self.take_timeout_fired();
                    return CallPoll::Ready(val);
                }
                unsafe { self.slot.cleanup_stale_fast_reply() };
                let _ = self.take_timeout_fired();
                let reason = env.try_take::<ExitReason>().unwrap_or(ExitReason::Noproc);
                return CallPoll::ServerExited(reason);
            }
            if let Some(mref) = call_monitor.take() {
                self.demonitor(mref, true);
            }
            unsafe { self.slot.cleanup_stale_fast_reply() };
            let _ = self.take_timeout_fired();
            if let Ok(resp) = env.try_take::<Resp>() {
                return CallPoll::Ready(resp);
            }
        }
        match timeout {
            Timeout::Ms(0) => {
                if let Some(mref) = call_monitor.take() {
                    self.demonitor(mref, true);
                }
                unsafe { self.slot.cleanup_stale_fast_reply() };
                CallPoll::TimedOut
            }
            Timeout::Infinity => CallPoll::Park(TIMEOUT_INFINITY),
            Timeout::Ms(ms) => {
                if self.take_timeout_fired() {
                    if let Some(val) =
                        unsafe { self.slot.try_take_fast_reply::<Resp>(reply_token) }
                    {
                        if let Some(mref) = call_monitor.take() {
                            self.demonitor(mref, true);
                        }
                        return CallPoll::Ready(val);
                    }
                    if let Some(mref) = call_monitor.take() {
                        self.demonitor(mref, true);
                    }
                    unsafe { self.slot.cleanup_stale_fast_reply() };
                    CallPoll::TimedOut
                } else {
                    CallPoll::Park(ms)
                }
            }
        }
    }

    pub fn poll_gen_call<Resp: Send + 'static>(
        &mut self,
        reply_token: u64,
        timeout: Timeout,
    ) -> CallPoll<Resp> {
        let mut none_mref = None;
        self.poll_gen_call_monitored(reply_token, &mut none_mref, timeout)
    }

    pub fn link(&mut self, other: Pid) -> bool {
        self.reds_left -= 2;
        link_between(self.shared, self.pid, other)
    }

    pub fn unlink(&mut self, other: Pid) {
        self.reds_left -= 2;
        unlink_between(self.shared, self.pid, other);
    }

    pub fn monitor(&mut self, target: Pid) -> MonitorRef {
        self.reds_left -= 2;
        monitor_between(self.shared, self.pid, target)
    }

    pub fn demonitor(&mut self, mref: MonitorRef, flush: bool) -> bool {
        self.reds_left -= 2;
        let existed = demonitor_between(self.shared, self.pid, mref);
        if flush {
            unsafe {
                let _ = self.slot.flush_monitor_down(mref.raw());
            }
        }
        existed
    }

    pub fn send_after<T: Send + 'static>(
        &mut self,
        delay_ms: u64,
        target: Pid,
        msg: T,
    ) -> Result<TimerRef, ProcError> {
        self.reds_left -= 2;
        schedule_biz_timer(
            self.shared,
            self.worker_idx,
            delay_ms,
            target,
            Envelope::user_info(self.pid, msg),
        )
    }

    pub fn cancel_timer(&mut self, tref: TimerRef) -> bool {
        self.reds_left -= 2;
        cancel_biz_timer(self.shared, tref)
    }

    pub fn read_timer(&mut self, tref: TimerRef) -> Option<u64> {
        self.reds_left -= 1;
        read_biz_timer(self.shared, tref)
    }

    #[inline]
    pub fn cursor_rewind(&mut self, mark_ref: Option<u64>) {
        unsafe { self.slot.cursor_rewind(mark_ref) };
    }

    #[inline]
    pub fn cursor_peek(&self) -> Option<&Envelope> {
        unsafe { self.slot.cursor_peek() }
    }

    #[inline]
    pub fn cursor_take(&mut self, clear_mark: Option<u64>) -> Option<Envelope> {
        let env = unsafe { self.slot.cursor_take(clear_mark) };
        if env.is_some() {
            let _ = self.take_timeout_fired();
        }
        env
    }

    #[inline]
    pub fn cursor_skip(&mut self) {
        let skipped = unsafe { self.slot.cursor_skip() };
        if (skipped & 15) == 0 {
            self.reds_left -= 1;
        }
    }

    #[inline]
    pub fn send_envelope_after(
        &mut self,
        delay_ms: u64,
        target: Pid,
        env: Envelope,
    ) -> Result<TimerRef, ProcError> {
        self.reds_left -= 2;
        schedule_biz_timer(self.shared, self.worker_idx, delay_ms, target, env)
    }

    /// Wake target or step it inline if idle on this worker.
    /// Returns `Some(broadcast_exit_reason)` if the target ran inline and crashed/exited before replying!
    #[inline]
    fn wake_or_step_call_target(
        &mut self,
        server: Pid,
        dst: &ProcessSlot,
        reply_token: u64,
    ) -> Option<ExitReason> {
        if server != self.pid && self.reds_left > 64 {
            let cur = dst.flags.load(Ordering::Acquire);
            if (cur & (FLAG_SCHEDULED | FLAG_EXITING)) == 0 && (cur & STATE_MASK) == STATE_WAITING {
                let nw = self.shared.worker_count();
                let dst_home = (dst.home_worker.load(Ordering::Relaxed) as usize) % nw;
                let home_ok = if nw <= 1 || dst_home == self.worker_idx {
                    true
                } else {
                    let bpw = usize::BITS as usize;
                    let mask = 1usize << (dst_home % bpw);
                    (self.shared.idle_bits.0[dst_home / bpw].load(Ordering::Relaxed) & mask) != 0
                };
                if home_ok {
                    let self_shared_id = (self.shared as *const SharedRuntime) as usize;
                    let depth = DIRECT_STEP_DEPTH.with(|c| c.get());
                    if depth < MAX_DIRECT_STEP_DEPTH {
                        let step_hops = ACTIVE_STEP_HOPS.try_with(|c| c.get()).unwrap_or(0);
                        if (step_hops & 1) != 0 {
                            if let Ok(Some((
                                active_id,
                                w_idx,
                                _next_ptr,
                                norm_ptr,
                                high_ptr,
                                wheel_ptr,
                            ))) = ACTIVE_PROC_WORKER.try_with(|c| c.get())
                            {
                                if active_id == self_shared_id {
                                let desired = (cur & !(STATE_MASK | FLAG_NOTIFIED))
                                    | STATE_RUNNING
                                    | FLAG_SCHEDULED;
                                if dst
                                    .flags
                                    .compare_exchange(
                                        cur,
                                        desired,
                                        Ordering::AcqRel,
                                        Ordering::Acquire,
                                    )
                                    .is_ok()
                                {
                                    return self.execute_claimed_target_inline(
                                        server,
                                        dst,
                                        reply_token,
                                        depth,
                                        w_idx,
                                        norm_ptr,
                                        high_ptr,
                                        wheel_ptr,
                                    );
                                }
                                }
                            }
                        }
                    }
                }
            }
        }
        self.shared
            .notify_slot(server.slot_index(), dst, Some(self.reds_left));
        None
    }

    #[allow(clippy::too_many_arguments)]
    fn execute_claimed_target_inline(
        &mut self,
        server: Pid,
        dst: &ProcessSlot,
        reply_token: u64,
        prev_depth: u8,
        w_idx: usize,
        norm_ptr: *const Worker<u32>,
        high_ptr: *const Worker<u32>,
        wheel_ptr: *mut HierarchicalWheel<RecvWait>,
    ) -> Option<ExitReason> {
        let slot_idx = server.slot_index();
        let norm_q = unsafe { &*norm_ptr };
        let high_q = unsafe { &*high_ptr };
        dst.home_worker.store(w_idx as u16, Ordering::Relaxed);
        {
            let cz = unsafe { dst.consumer_mut() };
            cz.timer_epoch = cz.timer_epoch.wrapping_add(1).max(1);
        }
        if (dst.generation.load(Ordering::Relaxed) & GEN_MASK) != server.generation() {
            park_or_reschedule_slot(slot_idx, dst, high_q, norm_q);
            return Some(ExitReason::Noproc);
        }
        let Some(step_fn) = (unsafe { dst.consumer_mut().resume_fn }) else {
            if let Some(cold) = dst.get_or_init_cold() {
                let mut g = cold.lock();
                if g.is_live_for(server.generation()) && g.exit_reason.is_none() {
                    g.exit_reason = Some(ExitReason::Normal);
                }
            }
            dst.flags
                .try_update(Ordering::AcqRel, Ordering::Acquire, |f| {
                    Some((f & !STATE_MASK) | STATE_RUNNABLE | FLAG_EXITING)
                })
                .ok();
            high_q.push(slot_idx);
            return Some(ExitReason::Normal);
        };

        let guard = DirectStepGuard {
            prev_depth,
            prev_waiter: INLINE_CALL_WAITER
                .with(|c| c.replace(Some((self.pid.raw(), reply_token)))),
            prev_outcome: LAST_STEP_OUTCOME.with(|c| c.take()),
        };
        DIRECT_STEP_DEPTH.with(|c| c.set(prev_depth + 1));

        let sub_budget = (self.reds_left / 2).clamp(64, 1024);
        let pcb_ptr = dst as *const ProcessSlot;
        let mut sub_ctx = ProcContext {
            shared: self.shared,
            worker_idx: w_idx,
            pid: server,
            slot: dst,
            initial_reds: sub_budget,
            reds_left: sub_budget,
            exit_override: None,
        };
        let sub_ctx_ptr = (&raw mut sub_ctx).cast::<()>();
        let call_res = catch_unwind(AssertUnwindSafe(|| unsafe {
            let _ = step_fn(pcb_ptr, sub_ctx_ptr, sub_budget);
            LAST_STEP_OUTCOME.with(|c| c.take())
        }));
        drop(guard);

        let outcome = match call_res {
            Ok(Some(out)) => out,
            Ok(None) => StepOutcome::Exited {
                reason: ExitReason::Normal,
                reds_used: 1,
            },
            Err(_) => StepOutcome::Exited {
                reason: ExitReason::Custom(Arc::from("panic")),
                reds_used: sub_budget,
            },
        };

        match outcome {
            StepOutcome::Exited { reason, reds_used } => {
                let spent = reds_used.max(1);
                dst.add_reductions_relaxed(spent as u64);
                self.reds_left -= spent;
                let broadcast_r = reason.broadcast_reason();
                let is_kill = matches!(reason, ExitReason::Kill);
                if !is_kill {
                    if let Some(cold) = dst.get_or_init_cold() {
                        let mut g = cold.lock();
                        if g.is_live_for(server.generation()) && g.exit_reason.is_none() {
                            g.exit_reason = Some(reason);
                        }
                    }
                }
                let extra = if is_kill {
                    FLAG_EXITING | FLAG_KILLED
                } else {
                    FLAG_EXITING
                };
                dst.flags
                    .try_update(Ordering::AcqRel, Ordering::Acquire, |f| {
                        Some((f & !STATE_MASK) | STATE_RUNNABLE | extra)
                    })
                    .ok();
                high_q.push(slot_idx);
                Some(broadcast_r)
            }
            StepOutcome::Yielded { reds_used } => {
                let spent = reds_used.max(1);
                dst.add_reductions_relaxed(spent as u64);
                self.reds_left -= spent;
                dst.sched_hops.store(0, Ordering::Relaxed);
                dst.flags
                    .try_update(Ordering::AcqRel, Ordering::Acquire, |f| {
                        Some((f & !STATE_MASK) | STATE_RUNNABLE)
                    })
                    .ok();
                if (dst.flags.load(Ordering::Relaxed) & (FLAG_SYS_PRIO | FLAG_EXITING)) != 0 {
                    high_q.push(slot_idx);
                } else {
                    norm_q.push(slot_idx);
                }
                None
            }
            StepOutcome::Hibernate { reds_used } => {
                let spent = reds_used.max(1);
                unsafe {
                    dst.add_reductions_relaxed(spent as u64);
                    dst.hibernate_shrink();
                    let cz = dst.consumer_mut();
                    let owner_w = cz.wait_timer_worker();
                    release_wait_timer_on_worker(
                        &mut cz.wait_timer_handle,
                        owner_w,
                        w_idx,
                        &mut *wheel_ptr,
                        self.shared,
                    );
                }
                self.reds_left -= spent;
                park_or_reschedule_slot(slot_idx, dst, high_q, norm_q);
                None
            }
            StepOutcome::WaitReceive {
                timeout_ms,
                reds_used,
            }
            | StepOutcome::WaitCall {
                timeout_ms,
                reds_used,
            } => {
                let is_wait_call = matches!(outcome, StepOutcome::WaitCall { .. });
                let spent = reds_used.max(1);
                let should_restub = self.shared.table.live_count() >= RESTUB_LIVE_WATERMARK;
                unsafe {
                    dst.add_reductions_relaxed(spent as u64);
                    if should_restub {
                        dst.restub_if_drained();
                    }
                    arm_or_release_wait_timer_on_worker(
                        slot_idx,
                        dst,
                        is_wait_call,
                        timeout_ms,
                        w_idx,
                        &mut *wheel_ptr,
                        self.shared,
                    );
                }
                self.reds_left -= spent;
                park_or_reschedule_slot(slot_idx, dst, high_q, norm_q);
                None
            }
        }
    }

    /// High-throughput synchronous `gen_server:call` fast path with zero-lock direct run-queue bypass
    /// AND automatic lazy `call_monitor` registration whenever parking asynchronously!
    #[inline]
    pub fn call_gen_server_fast<FastT: Copy + Send + 'static>(
        &mut self,
        server: Pid,
        mut env: Envelope,
        timeout_ms: u64,
    ) -> Result<Result<FastT, (u64, Option<MonitorRef>)>, ExitReason> {
        if server == self.pid {
            return Err(ExitReason::CallingSelf);
        }
        let dst = self.shared.table.resolve(server).ok_or(ExitReason::Noproc)?;
        let token = unsafe { self.slot.arm_call_waiting() };
        env.kind = EnvelopeKind::GenCall as u8;
        env.sender_or_mref = self.pid.raw();
        env.reply_token = token;
        if dst
            .push_envelope_for_gen(server.generation(), 0, env)
            .is_err()
        {
            unsafe { self.slot.cleanup_stale_fast_reply() };
            return Err(ExitReason::Noproc);
        }
        self.reds_left -= 2;
        let inline_crash = self.wake_or_step_call_target(server, dst, token);

        if let Some(fast_val) = unsafe { self.slot.try_take_fast_reply::<FastT>(token) } {
            let _ = self.take_timeout_fired();
            return Ok(Ok(fast_val));
        }
        if let Some(crash_reason) = inline_crash {
            unsafe { self.slot.cleanup_stale_fast_reply() };
            return Err(crash_reason);
        }

        let nw = self.shared.worker_count();
        if timeout_ms > 0 && server != self.pid && nw > 1 {
            let dst_home = (dst.home_worker.load(Ordering::Relaxed) as usize) % nw;
            if dst_home != self.worker_idx {
                let bpw = usize::BITS as usize;
                let mask = 1usize << (dst_home % bpw);
                let peer_active =
                    (self.shared.idle_bits.0[dst_home / bpw].load(Ordering::Relaxed) & mask) == 0;
                if peer_active {
                    let ready = (token << 2) | CALL_READY;
                    for spin in 0..384u32 {
                        std::hint::spin_loop();
                        if self.slot.call_epoch.load(Ordering::Relaxed) == ready {
                            if let Some(fast_val) =
                                unsafe { self.slot.try_take_fast_reply::<FastT>(token) }
                            {
                                let _ = self.take_timeout_fired();
                                self.reds_left -= 6;
                                return Ok(Ok(fast_val));
                            }
                            break;
                        }
                        if (spin & 7) == 7 {
                            let f = dst.flags.load(Ordering::Relaxed);
                            let st = f & STATE_MASK;
                            if (f & FLAG_EXITING) != 0
                                || (st != STATE_RUNNING && st != STATE_RUNNABLE)
                            {
                                break;
                            }
                        }
                    }
                }
            }
        }

        // Only attach `call_monitor` if we are genuinely going to park (`timeout_ms > 0`)!
        let mref_opt = if timeout_ms > 0 {
            Some(monitor_between(self.shared, self.pid, server))
        } else {
            None
        };
        Ok(Err((token, mref_opt)))
    }

    pub fn call_gen_server_envelope(
        &mut self,
        server: Pid,
        mut env: Envelope,
        timeout_ms: u64,
    ) -> Result<Result<Envelope, (u64, Option<MonitorRef>)>, ExitReason> {
        if server == self.pid {
            return Err(ExitReason::CallingSelf);
        }
        let dst = self.shared.table.resolve(server).ok_or(ExitReason::Noproc)?;
        // Keep `call_epoch` in `CALL_IDLE` (`arm_fast_slot = false`) so every replier
        // delivers a full typed `EnvelopeKind::GenReply` into the mailbox instead of
        // stranding a `<= 24B` reply inside the untyped `fast_reply` slot!
        let token = unsafe { self.slot.alloc_call_token(false) };
        env.kind = EnvelopeKind::GenCall as u8;
        env.sender_or_mref = self.pid.raw();
        env.reply_token = token;
        if dst
            .push_envelope_for_gen(server.generation(), 0, env)
            .is_err()
        {
            unsafe { self.slot.cleanup_stale_fast_reply() };
            return Err(ExitReason::Noproc);
        }
        self.reds_left -= 2;
        let inline_crash = self.wake_or_step_call_target(server, dst, token);
        let mut unlimited = self.reds_left.max(16);
        if let ScanOutcome::Matched(rep_env) = unsafe {
            self.slot.selective_receive_scan(None, &mut unlimited, |e| {
                e.kind == (EnvelopeKind::GenReply as u8) && e.reply_token == token
            })
        } {
            unsafe { self.slot.cleanup_stale_fast_reply() };
            let _ = self.take_timeout_fired();
            return Ok(Ok(rep_env));
        }
        if let Some(crash_reason) = inline_crash {
            unsafe { self.slot.cleanup_stale_fast_reply() };
            return Err(crash_reason);
        }
        let mref_opt = if timeout_ms > 0 {
            Some(monitor_between(self.shared, self.pid, server))
        } else {
            None
        };
        Ok(Err((token, mref_opt)))
    }

    pub fn poll_gen_call_envelope(
        &mut self,
        reply_token: u64,
        call_monitor: &mut Option<MonitorRef>,
        timeout: Timeout,
    ) -> CallPoll<Envelope> {
        let mref_raw = call_monitor.map_or(0, |m| m.raw());
        let mut unlimited = self.reds_left.max(16);
        if let ScanOutcome::Matched(env) = unsafe {
            self.slot
                .selective_receive_scan(None, &mut unlimited, |e| {
                    (e.kind == (EnvelopeKind::GenReply as u8) && e.reply_token == reply_token)
                        || (mref_raw != 0
                            && e.kind == (EnvelopeKind::SysDown as u8)
                            && e.sender_or_mref == mref_raw)
                })
        } {
            if env.kind == (EnvelopeKind::SysDown as u8) {
                *call_monitor = None;
                unsafe { self.slot.cleanup_stale_fast_reply() };
                let _ = self.take_timeout_fired();
                let reason = env.try_take::<ExitReason>().unwrap_or(ExitReason::Noproc);
                return CallPoll::ServerExited(reason);
            }
            if let Some(mref) = call_monitor.take() {
                self.demonitor(mref, true);
            }
            unsafe { self.slot.cleanup_stale_fast_reply() };
            let _ = self.take_timeout_fired();
            return CallPoll::Ready(env);
        }
        match timeout {
            Timeout::Ms(0) => {
                if let Some(mref) = call_monitor.take() {
                    self.demonitor(mref, true);
                }
                unsafe { self.slot.cleanup_stale_fast_reply() };
                CallPoll::TimedOut
            }
            Timeout::Infinity => CallPoll::Park(TIMEOUT_INFINITY),
            Timeout::Ms(ms) => {
                if self.take_timeout_fired() {
                    if let Some(mref) = call_monitor.take() {
                        self.demonitor(mref, true);
                    }
                    unsafe { self.slot.cleanup_stale_fast_reply() };
                    CallPoll::TimedOut
                } else {
                    CallPoll::Park(ms)
                }
            }
        }
    }

    pub fn start_gen_call_envelope(
        &mut self,
        server: Pid,
        mut env: Envelope,
        arm_fast_slot: bool,
    ) -> Result<(u64, Option<MonitorRef>), ExitReason> {
        if server == self.pid {
            return Err(ExitReason::CallingSelf);
        }
        let dst = self.shared.table.resolve(server).ok_or(ExitReason::Noproc)?;
        let token = unsafe { self.slot.alloc_call_token(arm_fast_slot) };
        env.kind = EnvelopeKind::GenCall as u8;
        env.sender_or_mref = self.pid.raw();
        env.reply_token = token;
        if dst
            .push_envelope_for_gen(server.generation(), 0, env)
            .is_err()
        {
            unsafe { self.slot.cleanup_stale_fast_reply() };
            return Err(ExitReason::Noproc);
        }
        self.reds_left -= 2;
        let inline_crash = self.wake_or_step_call_target(server, dst, token);
        if (self.slot.call_epoch.load(Ordering::Acquire) & CALL_STATE_MASK) == CALL_READY {
            return Ok((token, None));
        }
        if let Some(crash_reason) = inline_crash {
            unsafe { self.slot.cleanup_stale_fast_reply() };
            return Err(crash_reason);
        }
        let mref = monitor_between(self.shared, self.pid, server);
        Ok((token, Some(mref)))
    }

    pub fn poll_gen_call_with_tag<FastT: Copy + Send + 'static, BoxT: Send + 'static>(
        &mut self,
        reply_token: u64,
        call_monitor: &mut Option<MonitorRef>,
        expected_tag: u32,
        timeout: Timeout,
        use_fast: bool,
        decode_fast: impl FnOnce(FastT) -> BoxT,
    ) -> CallPoll<BoxT> {
        if use_fast {
            if let Some(fast_val) = unsafe { self.slot.try_take_fast_reply::<FastT>(reply_token) } {
                if let Some(mref) = call_monitor.take() {
                    self.demonitor(mref, true);
                }
                let _ = self.take_timeout_fired();
                return CallPoll::Ready(decode_fast(fast_val));
            }
        }
        let mref_raw = call_monitor.map_or(0, |m| m.raw());
        let mut unlimited = self.reds_left.max(16);
        if let ScanOutcome::Matched(env) = unsafe {
            self.slot
                .selective_receive_scan(None, &mut unlimited, |e| {
                    (e.kind == (EnvelopeKind::GenReply as u8) && e.reply_token == reply_token)
                        || (mref_raw != 0
                            && e.kind == (EnvelopeKind::SysDown as u8)
                            && e.sender_or_mref == mref_raw)
                })
        } {
            if env.kind == (EnvelopeKind::SysDown as u8) {
                *call_monitor = None;
                if use_fast {
                    if let Some(fast_val) =
                        unsafe { self.slot.try_take_fast_reply::<FastT>(reply_token) }
                    {
                        let _ = self.take_timeout_fired();
                        return CallPoll::Ready(decode_fast(fast_val));
                    }
                }
                unsafe { self.slot.cleanup_stale_fast_reply() };
                let _ = self.take_timeout_fired();
                let reason = env.try_take::<ExitReason>().unwrap_or(ExitReason::Noproc);
                return CallPoll::ServerExited(reason);
            }
            if let Some(mref) = call_monitor.take() {
                self.demonitor(mref, true);
            }
            unsafe { self.slot.cleanup_stale_fast_reply() };
            let _ = self.take_timeout_fired();
            if use_fast {
                if let Ok(fast_val) = env.try_take_with_tag::<FastT>(expected_tag) {
                    return CallPoll::Ready(decode_fast(fast_val));
                }
            } else if let Ok(val) = env.try_take_with_tag::<BoxT>(expected_tag) {
                return CallPoll::Ready(val);
            }
        }
        match timeout {
            Timeout::Ms(0) => {
                if let Some(mref) = call_monitor.take() {
                    self.demonitor(mref, true);
                }
                unsafe { self.slot.cleanup_stale_fast_reply() };
                CallPoll::TimedOut
            }
            Timeout::Infinity => CallPoll::Park(TIMEOUT_INFINITY),
            Timeout::Ms(ms) => {
                if self.take_timeout_fired() {
                    if use_fast {
                        if let Some(fast_val) =
                            unsafe { self.slot.try_take_fast_reply::<FastT>(reply_token) }
                        {
                            if let Some(mref) = call_monitor.take() {
                                self.demonitor(mref, true);
                            }
                            return CallPoll::Ready(decode_fast(fast_val));
                        }
                    }
                    if let Some(mref) = call_monitor.take() {
                        self.demonitor(mref, true);
                    }
                    unsafe { self.slot.cleanup_stale_fast_reply() };
                    CallPoll::TimedOut
                } else {
                    CallPoll::Park(ms)
                }
            }
        }
    }

    pub fn reply_to_fast_or_env<FastT: Copy + Send + 'static>(
        &mut self,
        caller: Pid,
        reply_token: u64,
        fast_opt: Option<FastT>,
        fallback_env: impl FnOnce() -> Envelope,
    ) -> bool {
        self.reds_left -= 1;
        let Some(caller_slot) = self.shared.table.resolve(caller) else {
            return false;
        };
        if let Some(fast_val) = fast_opt {
            if size_of::<FastT>() <= 24 && align_of::<FastT>() <= 8 {
                match caller_slot.try_write_fast_reply(reply_token, fast_val) {
                    Ok(true) => {
                        if INLINE_CALL_WAITER.with(|c| c.get())
                            != Some((caller.raw(), reply_token))
                        {
                            self.shared.notify_slot(
                                caller.slot_index(),
                                caller_slot,
                                Some(self.reds_left),
                            );
                        }
                        return true;
                    }
                    Ok(false) => return false,
                    Err(_) => {}
                }
            }
        }
        let expected = (reply_token << 2) | CALL_WAITING;
        if caller_slot.call_epoch.load(Ordering::Acquire) != expected {
            return false;
        }
        let mut env = fallback_env();
        env.kind = EnvelopeKind::GenReply as u8;
        env.reply_token = reply_token;
        if caller_slot
            .push_envelope_for_gen(caller.generation(), 0, env)
            .is_ok()
        {
            if INLINE_CALL_WAITER.with(|c| c.get()) != Some((caller.raw(), reply_token)) {
                self.shared
                    .notify_slot(caller.slot_index(), caller_slot, Some(self.reds_left));
            }
            true
        } else {
            false
        }
    }

    #[inline]
    pub fn exit_signal(&mut self, target: Pid, reason: ExitReason) -> bool {
        self.reds_left -= 2;
        let alive = self.shared.table.resolve(target).is_some();
        self.shared
            .deliver_exit_signal(self.pid, target, reason, target == self.pid);
        alive
    }

    pub fn register(&mut self, atom_id: u32, pid: Pid) -> bool {
        self.reds_left -= 2;
        let Some(slot) = self.shared.table.resolve(pid) else {
            return false;
        };
        let Some(cold) = slot.get_or_init_cold() else {
            return false;
        };
        let mut g = cold.lock();
        if !g.is_live_for(pid.generation()) || g.registered_name.is_some() {
            return false;
        }
        if self.shared.atoms.register(atom_id, pid) {
            g.registered_name = Some(atom_id);
            true
        } else {
            false
        }
    }

    pub fn unregister(&mut self, atom_id: u32) -> bool {
        self.reds_left -= 2;
        let Some(pid) = self.shared.atoms.whereis(atom_id) else {
            return false;
        };
        if !self.shared.atoms.unregister_expected(atom_id, Some(pid)) {
            return false;
        }
        if let Some(slot) = self.shared.table.resolve(pid) {
            if let Some(cold) = slot.cold_opt() {
                let mut g = cold.lock();
                if g.is_live_for(pid.generation()) && g.registered_name == Some(atom_id) {
                    g.registered_name = None;
                }
            }
        }
        true
    }

    #[inline]
    pub fn whereis(&mut self, atom_id: u32) -> Option<Pid> {
        self.reds_left -= 1;
        let pid = self.shared.atoms.whereis(atom_id)?;
        self.shared.table.resolve(pid).map(|_| pid)
    }

    #[inline]
    pub fn is_alive(&mut self, pid: Pid) -> bool {
        self.reds_left -= 1;
        let Some(slot) = self.shared.table.resolve(pid) else {
            return false;
        };
        let f = slot.flags.load(Ordering::Acquire);
        (f & STATE_MASK) != STATE_EXITING && (f & FLAG_EXITING) == 0
    }

    #[inline]
    pub fn process_info(&mut self, pid: Pid) -> Option<ProcessInfo> {
        self.reds_left -= 1;
        let slot = self.shared.table.resolve(pid)?;
        let f = slot.flags.load(Ordering::Acquire);
        if (f & STATE_MASK) == STATE_EXITING || (f & FLAG_EXITING) != 0 {
            return None;
        }
        Some(ProcessInfo {
            pid,
            state: f & STATE_MASK,
            trap_exit: (f & FLAG_TRAP_EXIT) != 0,
            approx_qlen: (slot.approx_qlen.load(Ordering::Relaxed) as i32).max(0) as u32,
            approx_qbytes_kib: (slot.approx_qbytes_kib_relaxed() as i32).max(0) as u32,
            reductions_total: slot.reductions_total_relaxed(),
            home_worker: slot.home_worker.load(Ordering::Relaxed),
            save_skipped_len: slot.save_skipped_len_relaxed(),
            heap_bytes: slot.heap_bytes_relaxed(),
        })
    }

    #[inline]
    pub fn hibernate_shrink_now(&mut self) {
        self.reds_left -= 2;
        unsafe { self.slot.hibernate_shrink() };
    }
}

// === Zero-Heap Inline-Frame Monomorphized Trampoline ===

/// Store the `StepOutcome` produced by a raw `JitResumeFn` invoked via `spawn_raw_pcb`.
#[inline(always)]
pub fn set_last_step_outcome(outcome: StepOutcome) {
    LAST_STEP_OUTCOME.with(|c| c.set(Some(outcome)));
}

struct InlineCell<S, F> {
    state: S,
    step: F,
}

unsafe fn inline_trampoline<S, F>(
    pcb: *const ProcessSlot,
    ctx_ptr: *mut (),
    _reds_left: i64,
) -> i64
where
    S: Send + 'static,
    F: FnMut(&mut S, &mut ProcContext<'_>) -> StepOutcome + Send + 'static,
{
    let slot = unsafe { &*pcb };
    let cz = unsafe { slot.consumer_mut() };
    let fz = unsafe { slot.frame_mut() };
    let cell_ptr = fz.inline_frame.as_mut_ptr().cast::<InlineCell<S, F>>();

    if ctx_ptr.is_null() {
        if cz.resume_state == 1 {
            cz.resume_state = u32::MAX;
            unsafe { std::ptr::drop_in_place(cell_ptr) };
        }
        return 0;
    }

    let ctx = unsafe { &mut *ctx_ptr.cast::<ProcContext<'_>>() };
    let cell = unsafe { &mut *cell_ptr };
    let outcome = (cell.step)(&mut cell.state, ctx);
    let cz_after = unsafe { slot.consumer_mut() };
    if matches!(outcome, StepOutcome::Exited { .. }) && cz_after.resume_state == 1 {
        cz_after.resume_state = u32::MAX;
        unsafe { std::ptr::drop_in_place(cell_ptr) };
    }
    LAST_STEP_OUTCOME.with(|c| c.set(Some(outcome)));
    0
}

unsafe fn boxed_trampoline<S, F>(
    pcb: *const ProcessSlot,
    ctx_ptr: *mut (),
    _reds_left: i64,
) -> i64
where
    S: Send + 'static,
    F: FnMut(&mut S, &mut ProcContext<'_>) -> StepOutcome + Send + 'static,
{
    let slot = unsafe { &*pcb };
    let cz = unsafe { slot.consumer_mut() };
    let fz = unsafe { slot.frame_mut() };
    let raw = fz.inline_frame[0] as usize as *mut InlineCell<S, F>;

    if ctx_ptr.is_null() {
        if cz.resume_state == 1 && !raw.is_null() {
            cz.resume_state = u32::MAX;
            fz.inline_frame[0] = 0;
            unsafe { drop(Box::from_raw(raw)) };
        }
        return 0;
    }

    let ctx = unsafe { &mut *ctx_ptr.cast::<ProcContext<'_>>() };
    let cell = unsafe { &mut *raw };
    let outcome = (cell.step)(&mut cell.state, ctx);
    let cz_after = unsafe { slot.consumer_mut() };
    let fz_after = unsafe { slot.frame_mut() };
    if matches!(outcome, StepOutcome::Exited { .. })
        && cz_after.resume_state == 1
        && !raw.is_null()
    {
        cz_after.resume_state = u32::MAX;
        fz_after.inline_frame[0] = 0;
        unsafe { drop(Box::from_raw(raw)) };
    }
    LAST_STEP_OUTCOME.with(|c| c.set(Some(outcome)));
    0
}

unsafe fn install_behavior_in_slot<S, F>(slot: &ProcessSlot, state: S, step: F)
where
    S: Send + 'static,
    F: FnMut(&mut S, &mut ProcContext<'_>) -> StepOutcome + Send + 'static,
{
    let cz = unsafe { slot.consumer_mut() };
    let fz = unsafe { slot.frame_mut() };
    let cell = InlineCell { state, step };
    if size_of::<InlineCell<S, F>>() <= size_of::<[u64; 16]>()
        && align_of::<InlineCell<S, F>>() <= align_of::<u64>()
    {
        unsafe {
            fz.inline_frame
                .as_mut_ptr()
                .cast::<InlineCell<S, F>>()
                .write(cell);
        }
        cz.resume_state = 1;
        cz.resume_fn = Some(inline_trampoline::<S, F>);
    } else {
        let boxed = Box::into_raw(Box::new(cell));
        fz.inline_frame[0] = boxed as usize as u64;
        cz.resume_state = 1;
        cz.resume_fn = Some(boxed_trampoline::<S, F>);
    }
}

// === Shared Lifecycle & Timer Helpers ===

fn reply_to_shared<R: Send + 'static>(
    shared: &SharedRuntime,
    from: From<R>,
    val: R,
    allow_next_reds: Option<i64>,
) -> bool {
    let Some(caller_slot) = shared.table.resolve(from.caller) else {
        return false;
    };
    let can_fast = (!std::mem::needs_drop::<R>() && size_of::<R>() <= 24 && align_of::<R>() <= 8)
        || (std::mem::needs_drop::<R>() && size_of::<R>() <= 16 && align_of::<R>() <= 8);

    if can_fast {
        match caller_slot.try_write_fast_reply(from.reply_token, val) {
            Ok(true) => {
                if INLINE_CALL_WAITER.with(|c| c.get())
                    != Some((from.caller.raw(), from.reply_token))
                {
                    shared.notify_slot(from.caller.slot_index(), caller_slot, allow_next_reds);
                }
                true
            }
            Ok(false) | Err(_) => false,
        }
    } else {
        let expected = (from.reply_token << 2) | CALL_WAITING;
        if caller_slot.call_epoch.load(Ordering::Acquire) != expected {
            return false;
        }
        let env = Envelope::gen_reply(from.reply_token, val);
        if caller_slot
            .push_envelope_for_gen(from.caller.generation(), 0, env)
            .is_ok()
        {
            shared.notify_slot(from.caller.slot_index(), caller_slot, allow_next_reds);
            true
        } else {
            false
        }
    }
}

fn link_between(shared: &SharedRuntime, a: Pid, b: Pid) -> bool {
    if a == b {
        return true;
    }
    let Some(slot_a) = shared.table.resolve(a) else {
        return false;
    };
    let Some(slot_b) = shared.table.resolve(b) else {
        shared.deliver_exit_signal(b, a, ExitReason::Noproc, false);
        return false;
    };
    let Some(cold_a) = slot_a.get_or_init_cold() else {
        return false;
    };
    let Some(cold_b) = slot_b.get_or_init_cold() else {
        shared.deliver_exit_signal(b, a, ExitReason::Noproc, false);
        return false;
    };
    let (mut ga, gb_opt) = lock_two_cold(a.slot_index(), cold_a, b.slot_index(), cold_b);
    let mut gb = gb_opt.expect("a != b");

    let fa = slot_a.flags.load(Ordering::Acquire);
    if !ga.is_live_for(a.generation())
        || (slot_a.generation.load(Ordering::Acquire) & GEN_MASK) != a.generation()
        || (fa & STATE_MASK) == STATE_EXITING
        || (fa & FLAG_EXITING) != 0
    {
        return false;
    }
    let fb = slot_b.flags.load(Ordering::Acquire);
    if !gb.is_live_for(b.generation())
        || (slot_b.generation.load(Ordering::Acquire) & GEN_MASK) != b.generation()
        || (fb & STATE_MASK) == STATE_EXITING
        || (fb & FLAG_EXITING) != 0
    {
        drop((ga, gb));
        shared.deliver_exit_signal(b, a, ExitReason::Noproc, false);
        return false;
    }
    ga.links.insert(b);
    gb.links.insert(a);
    true
}

fn unlink_between(shared: &SharedRuntime, a: Pid, b: Pid) {
    if a == b {
        return;
    }
    let (Some(slot_a), Some(slot_b)) = (shared.table.resolve(a), shared.table.resolve(b)) else {
        if let Some(slot_a) = shared.table.resolve(a) {
            if let Some(cold_a) = slot_a.cold_opt() {
                let mut ga = cold_a.lock();
                if ga.is_live_for(a.generation()) {
                    ga.links.remove(b);
                }
            }
        }
        return;
    };
    let (Some(cold_a), Some(cold_b)) = (slot_a.cold_opt(), slot_b.cold_opt()) else {
        return;
    };
    let (mut ga, gb_opt) = lock_two_cold(a.slot_index(), cold_a, b.slot_index(), cold_b);
    let mut gb = gb_opt.expect("a != b");
    if ga.is_live_for(a.generation()) {
        ga.links.remove(b);
    }
    if gb.is_live_for(b.generation()) {
        gb.links.remove(a);
    }
}

fn monitor_between(shared: &SharedRuntime, observer: Pid, target: Pid) -> MonitorRef {
    let raw_id = shared.next_ref.fetch_add(1, Ordering::Relaxed);
    let mref = MonitorRef::from_raw(raw_id).expect("non-zero monitor ref");

    let Some(obs_slot) = shared.table.resolve(observer) else {
        return mref;
    };
    let obs_gen = observer.generation();
    let send_noproc = || {
        let env = Envelope::sys_down(mref, target, ExitReason::Noproc);
        if obs_slot.push_envelope_for_gen(obs_gen, 0, env).is_ok() {
            shared.notify_slot(observer.slot_index(), obs_slot, None);
        }
    };

    let Some(tgt_slot) = shared.table.resolve(target) else {
        send_noproc();
        return mref;
    };
    let Some(cold_obs) = obs_slot.get_or_init_cold() else {
        return mref;
    };
    let Some(cold_tgt) = tgt_slot.get_or_init_cold() else {
        send_noproc();
        return mref;
    };

    if observer == target {
        let mut g = cold_obs.lock();
        if g.is_live_for(obs_gen) {
            g.monitors_out.insert(mref.raw(), target);
            g.monitors_in.insert(mref.raw(), observer);
        }
        return mref;
    }

    let (mut go, gt_opt) = lock_two_cold(
        observer.slot_index(),
        cold_obs,
        target.slot_index(),
        cold_tgt,
    );
    let mut gt = gt_opt.expect("observer != target");
    if !go.is_live_for(obs_gen)
        || (obs_slot.generation.load(Ordering::Acquire) & GEN_MASK) != obs_gen
    {
        return mref;
    }
    let tgt_flags = tgt_slot.flags.load(Ordering::Acquire);
    if !gt.is_live_for(target.generation())
        || (tgt_slot.generation.load(Ordering::Acquire) & GEN_MASK) != target.generation()
        || (tgt_flags & STATE_MASK) == STATE_EXITING
        || (tgt_flags & FLAG_EXITING) != 0
    {
        let early_reason = gt
            .exit_reason
            .clone()
            .map(|r| r.broadcast_reason())
            .unwrap_or(ExitReason::Noproc);
        drop((go, gt));
        let env = Envelope::sys_down(mref, target, early_reason);
        if obs_slot.push_envelope_for_gen(obs_gen, 0, env).is_ok() {
            shared.notify_slot(observer.slot_index(), obs_slot, None);
        }
        return mref;
    }
    go.monitors_out.insert(mref.raw(), target);
    gt.monitors_in.insert(mref.raw(), observer);
    mref
}

fn demonitor_between(shared: &SharedRuntime, observer: Pid, mref: MonitorRef) -> bool {
    let Some(obs_slot) = shared.table.resolve(observer) else {
        return false;
    };
    let Some(cold_obs) = obs_slot.cold_opt() else {
        return false;
    };
    let target = {
        let mut go = cold_obs.lock();
        if !go.is_live_for(observer.generation()) {
            return false;
        }
        go.monitors_out.remove(mref.raw())
    };
    let Some(target) = target else {
        return false;
    };
    if let Some(tgt_slot) = shared.table.resolve(target) {
        if let Some(cold_tgt) = tgt_slot.cold_opt() {
            let mut gt = cold_tgt.lock();
            if gt.is_live_for(target.generation()) {
                gt.monitors_in.remove(mref.raw());
            }
        }
    }
    true
}

fn schedule_biz_timer(
    shared: &SharedRuntime,
    worker_idx: usize,
    delay_ms: u64,
    target: Pid,
    env: Envelope,
) -> Result<TimerRef, ProcError> {
    if shared.stopped.load(Ordering::Relaxed) {
        return Err(ProcError::Stopped);
    }
    let now = Instant::now();
    let deadline = now
        .checked_add(Duration::from_millis(delay_ms))
        .ok_or(ProcError::DeadlineOverflow)?;

    let mut cur = shared.biz_timer_total.load(Ordering::Relaxed);
    loop {
        if cur >= shared.config.max_biz_timers {
            return Err(ProcError::TimerLimitReached);
        }
        match shared.biz_timer_total.compare_exchange_weak(
            cur,
            cur + 1,
            Ordering::AcqRel,
            Ordering::Relaxed,
        ) {
            Ok(_) => break,
            Err(actual) => cur = actual,
        }
    }

    let w_idx = worker_idx % shared.worker_count().min(1023);
    let shard = &shared.biz_wheels[w_idx].0;
    let (handle, wake_earlier) = {
        let mut wheel = shard.wheel.lock().unwrap_or_else(|e| e.into_inner());
        let prev_due = wheel.next_due();
        let h = wheel.insert_with_now(
            now,
            deadline,
            BizTimer {
                target_pid: target.raw(),
                env,
            },
        );
        shard.count.fetch_add(1, Ordering::Relaxed);
        let wake = prev_due.is_none_or(|p| deadline < p);
        (h, wake)
    };
    if wake_earlier {
        shared.wake_worker(w_idx);
    }
    Ok(TimerRef::encode(
        w_idx as u16,
        handle.generation(),
        handle.slot_index(),
    ))
}

fn cancel_biz_timer(shared: &SharedRuntime, tref: TimerRef) -> bool {
    let w_idx = tref.worker();
    if w_idx >= shared.biz_wheels.len() {
        return false;
    }
    let shard = &shared.biz_wheels[w_idx].0;
    let removed = {
        let mut wheel = shard.wheel.lock().unwrap_or_else(|e| e.into_inner());
        wheel.remove_gen30(tref.wheel_slot(), tref.odd_gen30())
    };
    if let Some(item) = removed {
        shard.count.fetch_sub(1, Ordering::Relaxed);
        shared.biz_timer_total.fetch_sub(1, Ordering::AcqRel);
        drop(item);
        true
    } else {
        false
    }
}

fn read_biz_timer(shared: &SharedRuntime, tref: TimerRef) -> Option<u64> {
    let w_idx = tref.worker();
    if w_idx >= shared.biz_wheels.len() {
        return None;
    }
    let now = approx_now();
    let shard = &shared.biz_wheels[w_idx].0;
    let wheel = shard.wheel.lock().unwrap_or_else(|e| e.into_inner());
    wheel.remaining_ms_gen30(tref.wheel_slot(), tref.odd_gen30(), now)
}

// === Per-Worker Dual-Wheel + 4000-Reductions Fair Scheduler Loop ===

fn release_wait_timer_on_worker(
    handle_raw: &mut u64,
    owner_worker: u16,
    worker_idx: usize,
    recv_wheel: &mut HierarchicalWheel<RecvWait>,
    shared: &SharedRuntime,
) {
    let raw = *handle_raw;
    if raw == 0 {
        return;
    }
    *handle_raw = 0;
    let Some(full_handle) = TimerHandle::from_raw(raw) else {
        return;
    };
    let owner_w = owner_worker as usize;
    if owner_w == worker_idx {
        // Generation-checked removal (`node.generation == full_handle.generation()`): zero ABA wrong-timer deletion!
        let _ = recv_wheel.remove(full_handle);
    } else if owner_w < shared.remote_queues.len() {
        shared.remote_queues[owner_w]
            .0
            .remote_cancels
            .push(full_handle);
    }
}

fn reap_process_on_worker(
    slot_idx: u32,
    reason: ExitReason,
    worker_idx: usize,
    recv_wheel: &mut HierarchicalWheel<RecvWait>,
    shared: &SharedRuntime,
) {
    let Some(slot) = shared.table.slot_by_index(slot_idx) else {
        return;
    };
    let live_gen = slot.generation.load(Ordering::Relaxed) & GEN_MASK;
    let dead_pid = Pid::local(live_gen, slot_idx);

    slot.flags
        .try_update(Ordering::AcqRel, Ordering::Acquire, |f| {
            Some((f & !STATE_MASK) | STATE_EXITING | FLAG_EXITING)
        })
        .ok();

    let cz = unsafe { slot.consumer_mut() };
    let owner_w = cz.wait_timer_worker();
    release_wait_timer_on_worker(
        &mut cz.wait_timer_handle,
        owner_w,
        worker_idx,
        recv_wheel,
        shared,
    );

    unsafe { slot.seal_and_cleanup_on_exit() };

    let mut links = crate::pcb::ColdLinkSet::new();
    let mut monitors_in = crate::pcb::ColdMonitorMap::new();
    let mut monitors_out = crate::pcb::ColdMonitorMap::new();
    let mut owned_resources = smallvec::SmallVec::<[OwnedResource; 2]>::new();
    let mut reg_name = None;
    let mut groups = smallvec::SmallVec::<[(u32, String); 1]>::new();

    // Seal `ProcessCold` in place under `link_lock` WITHOUT freeing its memory (INV-5 zero UAF!).
    if let Some(cold_ref) = slot.cold_opt() {
        let mut g = cold_ref.lock();
        g.sealed = true;
        g.live_gen = 0;
        g.parent = None;
        g.exit_reason = None;
        g.static_drop_map = None;
        links = std::mem::take(&mut g.links);
        monitors_in = std::mem::take(&mut g.monitors_in);
        monitors_out = std::mem::take(&mut g.monitors_out);
        owned_resources = std::mem::take(&mut g.owned_resources);
        reg_name = g.registered_name.take();
        groups = std::mem::take(&mut g.joined_groups);
    }

    unsafe { shared.table.release_reaped_slot(slot_idx, worker_idx) };

    if let Some(atom_id) = reg_name {
        shared.atoms.unregister_expected(atom_id, Some(dead_pid));
    }
    for (scope, grp) in groups {
        shared.groups.leave_all_instances(scope, &grp, dead_pid);
    }
    for (mref_raw, tgt_pid) in monitors_out {
        if let Some(tgt_slot) = shared.table.resolve(tgt_pid) {
            if let Some(ct) = tgt_slot.cold_opt() {
                let mut gt = ct.lock();
                if gt.is_live_for(tgt_pid.generation()) {
                    gt.monitors_in.remove(mref_raw);
                }
            }
        }
    }
    for res in owned_resources {
        (res.on_exit)(res.id, dead_pid, &reason);
    }

    let out_reason = reason.broadcast_reason();
    let total_fanout = links.len() + monitors_in.len();
    if total_fanout == 0 {
        return;
    }

    if total_fanout <= INLINE_SIGNAL_FANOUT_LIMIT {
        for peer in links {
            shared.deliver_exit_signal(dead_pid, peer, out_reason.clone(), true);
        }
        for (mref_raw, obs) in monitors_in {
            if let Some(mref) = MonitorRef::from_raw(mref_raw) {
                shared.deliver_monitor_down(mref, obs, dead_pid, out_reason.clone());
            }
        }
    } else {
        let mut batch = Vec::with_capacity(SIGNAL_CHUNK_SIZE);
        let mut target_w = worker_idx;
        let nw = shared.worker_count();
        let flush_batch = |items: Vec<SignalItem>, w: &mut usize| {
            let dst = *w % nw;
            *w = w.wrapping_add(1);
            shared.remote_queues[dst].0.signal_chunks.push(SignalChunk {
                from: dead_pid,
                items,
            });
            shared.wake_worker(dst);
        };
        for peer in links {
            batch.push(SignalItem::LinkExit {
                target: peer,
                reason: out_reason.clone(),
            });
            if batch.len() == SIGNAL_CHUNK_SIZE {
                flush_batch(
                    std::mem::replace(&mut batch, Vec::with_capacity(SIGNAL_CHUNK_SIZE)),
                    &mut target_w,
                );
            }
        }
        for (mref_raw, obs) in monitors_in {
            if let Some(mref) = MonitorRef::from_raw(mref_raw) {
                batch.push(SignalItem::MonitorDown {
                    mref,
                    observer: obs,
                    reason: out_reason.clone(),
                });
                if batch.len() == SIGNAL_CHUNK_SIZE {
                    flush_batch(
                        std::mem::replace(&mut batch, Vec::with_capacity(SIGNAL_CHUNK_SIZE)),
                        &mut target_w,
                    );
                }
            }
        }
        if !batch.is_empty() {
            flush_batch(batch, &mut target_w);
        }
    }
}

fn proc_worker_loop(
    worker_idx: usize,
    local_high: Worker<u32>,
    local_normal: Worker<u32>,
    shared: Arc<SharedRuntime>,
) {
    let mut recv_wheel: HierarchicalWheel<RecvWait> = HierarchicalWheel::new();
    let mut fired_recv: Vec<RecvWait> = Vec::with_capacity(256);
    let mut fired_biz: Vec<BizTimer> = Vec::with_capacity(BIZ_FIRE_BATCH);
    let mut next_slot = LocalSchedSlots::default();
    let mut steps_since_tick: u32 = 0;
    let mut reds_since_tick: i64 = 0;
    let mut high_burst: u8 = 0;
    let mut last_wheel_tick = Instant::now();
    let mut rng_seed = (worker_idx.wrapping_mul(2654435761)) ^ 0x9E37_79B9;
    let mut now_step_tick: u8 = 0;
    let mut recent_wait_slots = [u32::MAX; 4];
    let mut recent_wait_cursor: usize = 0;
    WORKER_CACHED_NOW.with(|c| c.set(Some(Instant::now())));

    let shared_id = Arc::as_ptr(&shared) as usize;
    struct WorkerTlsClearGuard;
    impl Drop for WorkerTlsClearGuard {
        fn drop(&mut self) {
            let _ = ACTIVE_STEP_HOPS.try_with(|c| c.set(0));
            let _ = ACTIVE_PROC_WORKER.try_with(|c| c.set(None));
        }
    }
    let _worker_tls_guard = WorkerTlsClearGuard;
    ACTIVE_PROC_WORKER.with(|c| {
        c.set(Some((
            shared_id,
            worker_idx,
            &raw mut next_slot,
            &local_normal as *const Worker<u32>,
            &local_high as *const Worker<u32>,
            &raw mut recv_wheel,
        )));
    });
    let nw = shared.worker_count();
    let bpw = usize::BITS as usize;
    let idle_word = &shared.idle_bits.0[worker_idx / bpw];
    let idle_mask = 1usize << (worker_idx % bpw);

    let tick_wheels_and_io = |now: Instant,
                              recv_wheel: &mut HierarchicalWheel<RecvWait>,
                              fired_recv: &mut Vec<RecvWait>,
                              fired_biz: &mut Vec<BizTimer>,
                              local_normal: &Worker<u32>| {
        let rq = &shared.remote_queues[worker_idx].0;
        loop {
            match rq.remote_cancels.steal() {
                Steal::Success(full_handle) => {
                    // Generation-safe removal: never deletes a slot already reused by another actor!
                    let _ = recv_wheel.remove(full_handle);
                }
                Steal::Retry => continue,
                Steal::Empty => break,
            }
        }

        loop {
            fired_recv.clear();
            let n = recv_wheel.expire_due(now, 512, fired_recv);
            if n == 0 {
                break;
            }
            for item in fired_recv.drain(..) {
                let Some(slot) = shared.table.slot_by_index(item.slot) else {
                    continue;
                };
                let mut cur = slot.flags.load(Ordering::Acquire);
                loop {
                    let st = cur & STATE_MASK;
                    if st != STATE_WAITING || (cur & FLAG_SCHEDULED) != 0 {
                        break;
                    }
                    let desired =
                        (cur & !STATE_MASK) | STATE_RUNNABLE | FLAG_SCHEDULED | FLAG_TIMEOUT_FIRED;
                    match slot.flags.compare_exchange_weak(
                        cur,
                        desired,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    ) {
                        Ok(_) => {
                            let cz = unsafe { slot.consumer_mut() };
                            if cz.timer_epoch == item.epoch {
                                cz.wait_timer_handle = 0;
                                local_normal.push(item.slot);
                            } else {
                                // Self-invalidated stale wheel node (INV-6): clear timeout flag and restore WAITING unless notified.
                                slot.flags.fetch_and(!FLAG_TIMEOUT_FIRED, Ordering::Relaxed);
                                let f_now = slot.flags.load(Ordering::Acquire);
                                let should_requeue = (f_now & (FLAG_NOTIFIED | FLAG_EXITING)) != 0
                                    || slot
                                        .flags
                                        .compare_exchange(
                                            (f_now & !(STATE_MASK | FLAG_TIMEOUT_FIRED))
                                                | STATE_RUNNABLE
                                                | FLAG_SCHEDULED,
                                            (f_now
                                                & !(STATE_MASK
                                                    | FLAG_SCHEDULED
                                                    | FLAG_TIMEOUT_FIRED))
                                                | STATE_WAITING,
                                            Ordering::AcqRel,
                                            Ordering::Acquire,
                                        )
                                        .is_err();
                                if should_requeue {
                                    local_normal.push(item.slot);
                                }
                            }
                            break;
                        }
                        Err(actual) => cur = actual,
                    }
                }
            }
        }

        fired_biz.clear();
        {
            let shard = &shared.biz_wheels[worker_idx].0;
            if shard.count.load(Ordering::Relaxed) > 0 {
                let mut wheel = shard.wheel.lock().unwrap_or_else(|e| e.into_inner());
                let n = wheel.expire_due(now, BIZ_FIRE_BATCH, fired_biz);
                if n > 0 {
                    shard.count.fetch_sub(n, Ordering::Relaxed);
                    shared.biz_timer_total.fetch_sub(n, Ordering::AcqRel);
                }
            }
        }
        for biz in fired_biz.drain(..) {
            let target = Pid::from_raw(biz.target_pid);
            if let Some(dst_slot) = shared.table.resolve(target) {
                if dst_slot
                    .push_envelope_for_gen(target.generation(), 0, biz.env)
                    .is_ok()
                {
                    shared.notify_slot(target.slot_index(), dst_slot, None);
                }
            }
        }

    };

    let mut local_io_ver: u64 = 0;
    let mut local_io_hook: Option<Arc<dyn IdlePollHook>> = None;
    let refresh_and_poll_home_io = |local_io_ver: &mut u64,
                                    local_io_hook: &mut Option<Arc<dyn IdlePollHook>>,
                                    _local_normal: &Worker<u32>|
     -> bool {
        if !shared.has_io_hook.load(Ordering::Relaxed) {
            return false;
        }
        let ver = shared.io_hook_version.load(Ordering::Acquire);
        if ver != *local_io_ver || local_io_hook.is_none() {
            *local_io_ver = ver;
            *local_io_hook = shared
                .io_hook
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_ref()
                .and_then(|w| w.upgrade());
        }
        let Some(ref hook) = *local_io_hook else {
            return false;
        };
        let _io_scope = IoPollScopeGuard::enter();
        hook.poll_home_nonblocking(worker_idx)
    };

    let pop_next_work = |next_slot: &mut LocalSchedSlots,
                         local_high: &Worker<u32>,
                         local_normal: &Worker<u32>,
                         high_burst: &mut u8,
                         _rng_seed: &mut usize|
     -> Option<NextSlotItem> {
        let rq = &shared.remote_queues[worker_idx].0;

        // Enforce `HIGH_RUNQ_BURST_LIMIT = 8` anti-starvation interleaving:
        // if 8 high-priority turns ran consecutively and normal work is waiting, yield 1 slot to normal work!
        let force_normal_interleave = *high_burst >= HIGH_RUNQ_BURST_LIMIT
            && (next_slot.next.is_some()
                || !next_slot.local_io.is_empty()
                || next_slot.lookahead.is_some()
                || !local_normal.is_empty()
                || !rq.ext_normal.is_empty());

        if !force_normal_interleave {
            if !rq.signal_chunks.is_empty() {
                let mut chunks_run = 0u8;
                while chunks_run < HIGH_RUNQ_BURST_LIMIT {
                    match rq.signal_chunks.steal() {
                        Steal::Success(chunk) => {
                            shared.execute_signal_chunk(chunk);
                            chunks_run += 1;
                        }
                        Steal::Retry => continue,
                        Steal::Empty => break,
                    }
                }
                if chunks_run > 0 {
                    *high_burst = high_burst.saturating_add(chunks_run);
                    if *high_burst >= HIGH_RUNQ_BURST_LIMIT
                        && (next_slot.next.is_some()
                            || next_slot.lookahead.is_some()
                            || !local_normal.is_empty()
                            || !rq.ext_normal.is_empty())
                    {
                        *high_burst = 0;
                        if let Some(pair) = next_slot.next.take() {
                            return Some(pair);
                        }
                        if let Some(s) = next_slot.lookahead.take().or_else(|| local_normal.pop()) {
                            if !local_normal.is_empty() {
                                if let Some(nxt) = local_normal.pop() {
                                    prefetch_pcb_slot(&shared.table, nxt);
                                    next_slot.lookahead = Some(nxt);
                                }
                            }
                            return Some((s, CONTEXT_REDS, 0));
                        }
                    }
                }
            }

            if !local_high.is_empty() {
                if let Some(s) = local_high.pop() {
                    *high_burst = high_burst.saturating_add(1);
                    return Some((s, CONTEXT_REDS, 0));
                }
            }
            if !rq.ext_high.is_empty() {
                loop {
                    match rq.ext_high.steal_batch_and_pop(local_high) {
                        Steal::Success(s) => {
                            *high_burst = high_burst.saturating_add(1);
                            return Some((s, CONTEXT_REDS, 0));
                        }
                        Steal::Retry => continue,
                        Steal::Empty => break,
                    }
                }
            }
        }

        *high_burst = 0;
        if let Some(pair) = next_slot.next.take() {
            return Some(pair);
        }
        if let Some(s) = next_slot.local_io.pop_front() {
            if let Some(&nxt) = next_slot.local_io.front() {
                prefetch_pcb_slot(&shared.table, nxt);
            }
            return Some((s, CONTEXT_REDS, 0));
        }

        if let Some(s) = next_slot.lookahead.take().or_else(|| local_normal.pop()) {
            if !local_normal.is_empty() {
                if let Some(nxt) = local_normal.pop() {
                    prefetch_pcb_slot(&shared.table, nxt);
                    next_slot.lookahead = Some(nxt);
                }
            }
            return Some((s, CONTEXT_REDS, 0));
        }
        loop {
            match rq.ext_normal.steal_batch_and_pop(local_normal) {
                Steal::Success(s) => {
                    if !local_normal.is_empty() {
                        if let Some(nxt) = local_normal.pop() {
                            prefetch_pcb_slot(&shared.table, nxt);
                            next_slot.lookahead = Some(nxt);
                        }
                    }
                    return Some((s, CONTEXT_REDS, 0));
                }
                Steal::Retry => continue,
                Steal::Empty => break,
            }
        }

        // If we skipped `high_runq` for interleave and normal turned out empty, drain high now.
        if let Some(s) = local_high.pop() {
            *high_burst = 1;
            return Some((s, CONTEXT_REDS, 0));
        }
        None
    };

    let steal_peer_work = |local_high: &Worker<u32>,
                           local_normal: &Worker<u32>,
                           high_burst: &mut u8,
                           rng_seed: &mut usize|
     -> Option<NextSlotItem> {
        if nw > 1 {
            *rng_seed = rng_seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let base = *rng_seed % nw;
            let high_s = shared.high_stealers.get();
            let norm_s = shared.normal_stealers.get();
            for off in 1..nw {
                let peer = (base + off) % nw;
                if let Steal::Success(chunk) = shared.remote_queues[peer].0.signal_chunks.steal() {
                    shared.execute_signal_chunk(chunk);
                }
                if let Some(hs) = high_s {
                    if let Steal::Success(s) = hs[peer].steal_batch_and_pop(local_high) {
                        *high_burst = 1;
                        return Some((s, CONTEXT_REDS, 0));
                    }
                }
                if let Steal::Success(s) = shared.remote_queues[peer]
                    .0
                    .ext_high
                    .steal_batch_and_pop(local_high)
                {
                    *high_burst = 1;
                    return Some((s, CONTEXT_REDS, 0));
                }
                if let Some(ns) = norm_s {
                    if let Steal::Success(s) = ns[peer].steal_batch_and_pop(local_normal) {
                        return Some((s, CONTEXT_REDS, 0));
                    }
                }
                if let Steal::Success(s) = shared.remote_queues[peer]
                    .0
                    .ext_normal
                    .steal_batch_and_pop(local_normal)
                {
                    return Some((s, CONTEXT_REDS, 0));
                }
            }
        }
        None
    };

    while !shared.stopped.load(Ordering::Acquire) {
        let check_wheel_now = if reds_since_tick >= WHEEL_TICK_REDS {
            true
        } else if (steps_since_tick & 31) == 0 {
            let has_wheel_work = recv_wheel.next_due().is_some()
                || shared.biz_wheels[worker_idx].0.count.load(Ordering::Relaxed) > 0
                || shared.has_io_hook.load(Ordering::Relaxed)
                || !shared.remote_queues[worker_idx].0.remote_cancels.is_empty();
            has_wheel_work && last_wheel_tick.elapsed() >= WHEEL_TICK_INTERVAL
        } else {
            false
        };
        if check_wheel_now {
            let now = Instant::now();
            tick_wheels_and_io(
                now,
                &mut recv_wheel,
                &mut fired_recv,
                &mut fired_biz,
                &local_normal,
            );
            let _ = refresh_and_poll_home_io(&mut local_io_ver, &mut local_io_hook, &local_normal);
            reds_since_tick = 0;
            steps_since_tick = 0;
            last_wheel_tick = now;
        } else if (steps_since_tick & 15) == 15 {
            let _ = refresh_and_poll_home_io(&mut local_io_ver, &mut local_io_hook, &local_normal);
        }
        steps_since_tick = steps_since_tick.wrapping_add(1);

        let mut work_item = pop_next_work(
            &mut next_slot,
            &local_high,
            &local_normal,
            &mut high_burst,
            &mut rng_seed,
        );
        // Harvest ready I/O on this worker's home epoll shard BEFORE stealing from peers
        // so socket-owning actors preserve core/shard affinity with zero cross-core ping-pong.
        if work_item.is_none() {
            if refresh_and_poll_home_io(&mut local_io_ver, &mut local_io_hook, &local_normal) {
                work_item = pop_next_work(
                    &mut next_slot,
                    &local_high,
                    &local_normal,
                    &mut high_burst,
                    &mut rng_seed,
                );
            }
            if work_item.is_none() {
                work_item = steal_peer_work(&local_high, &local_normal, &mut high_burst, &mut rng_seed);
            }
        }
        if work_item.is_none() && nw > 1 && !shared.has_io_hook.load(Ordering::Relaxed) {
            let rq = &shared.remote_queues[worker_idx].0;
            for _ in 0..16u32 {
                for _ in 0..4 {
                    std::hint::spin_loop();
                }
                if !rq.ext_high.is_empty() {
                    if let Steal::Success(s) = rq.ext_high.steal_batch_and_pop(&local_high) {
                        work_item = Some((s, CONTEXT_REDS, 0));
                        break;
                    }
                }
                if !rq.ext_normal.is_empty() {
                    if let Steal::Success(s) = rq.ext_normal.steal_batch_and_pop(&local_normal) {
                        work_item = Some((s, CONTEXT_REDS, 0));
                        break;
                    }
                }
                if shared.stopped.load(Ordering::Relaxed) {
                    break;
                }
            }
        }
        let Some((slot_idx, budget_reds, cur_chain_hops)) = work_item else {
            let now = Instant::now();
            tick_wheels_and_io(
                now,
                &mut recv_wheel,
                &mut fired_recv,
                &mut fired_biz,
                &local_normal,
            );
            last_wheel_tick = now;
            if let Some(work) = pop_next_work(
                &mut next_slot,
                &local_high,
                &local_normal,
                &mut high_burst,
                &mut rng_seed,
            )
            .or_else(|| steal_peer_work(&local_high, &local_normal, &mut high_burst, &mut rng_seed))
            {
                next_slot.next = Some(work);
                continue;
            }

            shared.parked_count.0.fetch_add(1, Ordering::SeqCst);
            idle_word.fetch_or(idle_mask, Ordering::SeqCst);

            if shared.stopped.load(Ordering::SeqCst) {
                if (idle_word.fetch_and(!idle_mask, Ordering::SeqCst) & idle_mask) != 0 {
                    shared.parked_count.0.fetch_sub(1, Ordering::SeqCst);
                }
                break;
            }

            if let Some(work) = pop_next_work(
                &mut next_slot,
                &local_high,
                &local_normal,
                &mut high_burst,
                &mut rng_seed,
            )
            .or_else(|| steal_peer_work(&local_high, &local_normal, &mut high_burst, &mut rng_seed))
            {
                if (idle_word.fetch_and(!idle_mask, Ordering::SeqCst) & idle_mask) != 0 {
                    shared.parked_count.0.fetch_sub(1, Ordering::SeqCst);
                }
                next_slot.next = Some(work);
                continue;
            }

            let now2 = Instant::now();
            let mut min_due: Option<Instant> = recv_wheel.next_due();
            {
                let shard = &shared.biz_wheels[worker_idx].0;
                if shard.count.load(Ordering::Acquire) > 0 {
                    let wheel = shard.wheel.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(bd) = wheel.next_due() {
                        min_due = Some(min_due.map_or(bd, |d| d.min(bd)));
                    }
                }
            }
            if let Some(ref hook) = local_io_hook {
                if let Some(id) = hook.next_deadline(worker_idx) {
                    min_due = Some(min_due.map_or(id, |d| d.min(id)));
                }
            }

            let sleep_dur = match min_due {
                Some(due) if due <= now2 => Duration::ZERO,
                Some(due) => (due - now2).min(Duration::from_secs(60)),
                None => Duration::from_millis(50),
            };

            if !sleep_dur.is_zero() && (idle_word.load(Ordering::SeqCst) & idle_mask) != 0 {
                let mut handled = false;
                if let Some(ref hook) = local_io_hook {
                    let poll_ms = (sleep_dur.as_nanos().saturating_add(999_999) / 1_000_000)
                        .clamp(1, i32::MAX as u128) as i32;
                    let should_park = || {
                        !shared.stopped.load(Ordering::Relaxed)
                            && (idle_word.load(Ordering::SeqCst) & idle_mask) != 0
                    };
                    let block_res = {
                        let _io_scope = IoPollScopeGuard::enter();
                        hook.poll_blocking(worker_idx, poll_ms, &should_park)
                    };
                    if block_res.is_some() {
                        handled = true;
                    }
                }
                if !handled && (idle_word.load(Ordering::SeqCst) & idle_mask) != 0 {
                    thread::park_timeout(sleep_dur);
                }
            }

            if (idle_word.fetch_and(!idle_mask, Ordering::SeqCst) & idle_mask) != 0 {
                shared.parked_count.0.fetch_sub(1, Ordering::SeqCst);
            }
            WORKER_CACHED_NOW.with(|c| c.set(Some(Instant::now())));
            continue;
        };

        let Some(slot) = shared.table.slot_by_index(slot_idx) else {
            continue;
        };
        slot.home_worker.store(worker_idx as u16, Ordering::Relaxed);
        now_step_tick = now_step_tick.wrapping_add(1);
        if (now_step_tick & 7) == 0 {
            WORKER_CACHED_NOW.with(|c| c.set(Some(Instant::now())));
        }

        {
            let cz = unsafe { slot.consumer_mut() };
            cz.timer_epoch = cz.timer_epoch.wrapping_add(1).max(1);
        }

        let fast_cur = slot.flags.load(Ordering::Acquire);
        let prev_flags =
            if (fast_cur & (STATE_MASK | FLAG_NOTIFIED | FLAG_EXITING)) == STATE_RUNNING {
                fast_cur
            } else {
                slot.flags
                    .try_update(Ordering::AcqRel, Ordering::Acquire, |f| {
                        Some((f & !(STATE_MASK | FLAG_NOTIFIED)) | STATE_RUNNING)
                    })
                    .unwrap_or(0)
            };

        if (prev_flags & FLAG_EXITING) != 0 {
            let reason = if (prev_flags & FLAG_KILLED) != 0 {
                ExitReason::Kill
            } else {
                slot.cold_opt()
                    .and_then(|c| c.lock().exit_reason.take())
                    .unwrap_or(ExitReason::Killed)
            };
            reap_process_on_worker(slot_idx, reason, worker_idx, &mut recv_wheel, &shared);
            reds_since_tick += 4;
            continue;
        }

        let live_gen = slot.generation.load(Ordering::Relaxed) & GEN_MASK;
        let pid = Pid::local(live_gen, slot_idx);
        let Some(step_fn) = (unsafe { slot.consumer_mut().resume_fn }) else {
            reap_process_on_worker(
                slot_idx,
                ExitReason::Normal,
                worker_idx,
                &mut recv_wheel,
                &shared,
            );
            continue;
        };

        ACTIVE_STEP_HOPS.with(|c| c.set((u16::from(cur_chain_hops) << 1) | 1));

        let pcb_ptr = slot as *const ProcessSlot;
        let mut ctx = ProcContext {
            shared: &shared,
            worker_idx,
            pid,
            slot,
            initial_reds: budget_reds,
            reds_left: budget_reds,
            exit_override: None,
        };
        let ctx_ptr = (&raw mut ctx).cast::<()>();

        let call_res = catch_unwind(AssertUnwindSafe(|| unsafe {
            let _ = step_fn(pcb_ptr, ctx_ptr, budget_reds);
            LAST_STEP_OUTCOME.with(|c| c.take())
        }));

        ACTIVE_STEP_HOPS.with(|c| c.set(0));

        let outcome = match call_res {
            Ok(Some(out)) => out,
            Ok(None) => StepOutcome::Exited {
                reason: ExitReason::Normal,
                reds_used: 1,
            },
            Err(_) => StepOutcome::Exited {
                reason: ExitReason::Custom(Arc::from("panic")),
                reds_used: budget_reds,
            },
        };

        match outcome {
            StepOutcome::Exited { reason, reds_used } => {
                slot.add_reductions_relaxed(reds_used.max(1) as u64);
                reds_since_tick += reds_used.max(1);
                reap_process_on_worker(slot_idx, reason, worker_idx, &mut recv_wheel, &shared);
            }
            StepOutcome::Yielded { reds_used } => {
                slot.add_reductions_relaxed(reds_used.max(1) as u64);
                reds_since_tick += reds_used.max(1);
                slot.sched_hops.store(0, Ordering::Relaxed);
                slot.flags
                    .try_update(Ordering::AcqRel, Ordering::Acquire, |f| {
                        Some((f & !STATE_MASK) | STATE_RUNNABLE)
                    })
                    .ok();
                let had_other =
                    next_slot.next.is_some() || next_slot.lookahead.is_some() || !local_normal.is_empty() || !local_high.is_empty();
                if (slot.flags.load(Ordering::Relaxed) & (FLAG_SYS_PRIO | FLAG_EXITING)) != 0 {
                    local_high.push(slot_idx);
                } else {
                    local_normal.push(slot_idx);
                }
                if had_other
                    && shared.worker_count() > 1
                    && shared.parked_count.0.load(Ordering::Relaxed) > 0
                {
                    std::sync::atomic::fence(Ordering::SeqCst);
                    shared.wake_any_preferred((worker_idx + 1) % shared.worker_count());
                }
            }
            StepOutcome::Hibernate { reds_used } => {
                unsafe {
                    slot.add_reductions_relaxed(reds_used.max(1) as u64);
                    slot.hibernate_shrink();
                    let cz = slot.consumer_mut();
                    let owner_w = cz.wait_timer_worker();
                    release_wait_timer_on_worker(
                        &mut cz.wait_timer_handle,
                        owner_w,
                        worker_idx,
                        &mut recv_wheel,
                        &shared,
                    );
                }
                park_or_reschedule_slot(slot_idx, slot, &local_high, &local_normal);
            }
            StepOutcome::WaitReceive {
                timeout_ms,
                reds_used,
            }
            | StepOutcome::WaitCall {
                timeout_ms,
                reds_used,
            } => {
                let is_wait_call = matches!(outcome, StepOutcome::WaitCall { .. });
                let spent = reds_used.max(1);
                let is_hot_repeat = recent_wait_slots.contains(&slot_idx);
                if !is_hot_repeat {
                    recent_wait_slots[recent_wait_cursor] = slot_idx;
                    recent_wait_cursor = (recent_wait_cursor + 1) & 3;
                }
                let should_restub =
                    !is_hot_repeat && shared.table.live_count() >= RESTUB_LIVE_WATERMARK;
                unsafe {
                    slot.add_reductions_relaxed(spent as u64);
                    if should_restub {
                        slot.restub_if_drained();
                    }
                }
                reds_since_tick += spent;

                unsafe {
                    arm_or_release_wait_timer_on_worker(
                        slot_idx,
                        slot,
                        is_wait_call,
                        timeout_ms,
                        worker_idx,
                        &mut recv_wheel,
                        &shared,
                    );
                }

                park_or_reschedule_slot(slot_idx, slot, &local_high, &local_normal);
            }
        }
    }
}

/// Shared Protocol 5.3 timer arming/rescheduling for both worker-loop turns and same-core
/// `execute_claimed_target_inline` direct steps (eliminating the redundant 2nd `norm_q` turn!).
///
/// # Safety
/// Caller must hold exclusive `FLAG_SCHEDULED` ownership of `slot` and unique access to `recv_wheel`.
#[inline]
unsafe fn arm_or_release_wait_timer_on_worker(
    slot_idx: u32,
    slot: &ProcessSlot,
    is_wait_call: bool,
    timeout_ms: u64,
    worker_idx: usize,
    recv_wheel: &mut HierarchicalWheel<RecvWait>,
    shared: &SharedRuntime,
) {
    let cur_flags = slot.flags.load(Ordering::Acquire);
    let already_woken = (cur_flags & (FLAG_NOTIFIED | FLAG_EXITING)) != 0
        || (is_wait_call
            && (slot.call_epoch.load(Ordering::Acquire) & CALL_STATE_MASK) == CALL_READY);

    let cz = unsafe { slot.consumer_mut() };
    if already_woken {
        return;
    }
    if timeout_ms == TIMEOUT_INFINITY {
        let owner_w = cz.wait_timer_worker();
        release_wait_timer_on_worker(
            &mut cz.wait_timer_handle,
            owner_w,
            worker_idx,
            recv_wheel,
            shared,
        );
    } else if timeout_ms == 0 {
        let owner_w = cz.wait_timer_worker();
        release_wait_timer_on_worker(
            &mut cz.wait_timer_handle,
            owner_w,
            worker_idx,
            recv_wheel,
            shared,
        );
        slot.flags
            .fetch_or(FLAG_TIMEOUT_FIRED | FLAG_NOTIFIED, Ordering::AcqRel);
    } else {
        let now = approx_now();
        let due = now + Duration::from_millis(timeout_ms);
        let new_epoch = cz.timer_epoch;
        let mut rescheduled = false;
        if cz.wait_timer_handle != 0 {
            let prev_w = cz.wait_timer_worker() as usize;
            if let Some(prev_handle) = TimerHandle::from_raw(cz.wait_timer_handle) {
                if prev_w == worker_idx {
                    rescheduled = recv_wheel.reschedule_in_place(prev_handle, due, |w| {
                        w.slot = slot_idx;
                        w.epoch = new_epoch;
                    });
                    if !rescheduled {
                        let _ = recv_wheel.remove(prev_handle);
                        cz.wait_timer_handle = 0;
                    }
                } else {
                    if prev_w < shared.remote_queues.len() {
                        shared.remote_queues[prev_w]
                            .0
                            .remote_cancels
                            .push(prev_handle);
                    }
                    cz.wait_timer_handle = 0;
                }
            } else {
                cz.wait_timer_handle = 0;
            }
        }
        if !rescheduled {
            let h = recv_wheel.insert_with_now(
                now,
                due,
                RecvWait {
                    slot: slot_idx,
                    epoch: new_epoch,
                },
            );
            cz.wait_timer_handle = h.raw();
            cz.set_wait_timer_worker(worker_idx as u16);
        }
    }
}

#[inline]
fn park_or_reschedule_slot(
    slot_idx: u32,
    slot: &ProcessSlot,
    local_high: &Worker<u32>,
    local_normal: &Worker<u32>,
) {
    slot.sched_hops.store(0, Ordering::Relaxed);
    let mut cur = slot.flags.load(Ordering::Acquire);
    loop {
        let call_ready = (slot.call_epoch.load(Ordering::Acquire) & CALL_STATE_MASK) == CALL_READY;
        if (cur & (FLAG_NOTIFIED | FLAG_EXITING)) != 0 || call_ready {
            let desired = (cur & !(STATE_MASK | FLAG_NOTIFIED)) | STATE_RUNNABLE;
            match slot.flags.compare_exchange_weak(
                cur,
                desired,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => {
                    if (desired & (FLAG_SYS_PRIO | FLAG_EXITING)) != 0 {
                        local_high.push(slot_idx);
                    } else {
                        local_normal.push(slot_idx);
                    }
                    return;
                }
                Err(actual) => cur = actual,
            }
        } else {
            let desired = (cur & !(STATE_MASK | FLAG_SCHEDULED)) | STATE_WAITING;
            match slot.flags.compare_exchange_weak(
                cur,
                desired,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return,
                Err(actual) => cur = actual,
            }
        }
    }
}

// === Public `ProcRuntime` & `ProcHandle` ===

pub struct ProcRuntime {
    handle: ProcHandle,
    workers: Vec<JoinHandle<()>>,
}

#[derive(Clone)]
pub struct ProcHandle {
    shared: Arc<SharedRuntime>,
}

impl ProcRuntime {
    pub fn start(mut config: ProcConfig) -> Self {
        config.workers = config.workers.clamp(1, usize::from(u16::MAX));
        let nw = config.workers;
        crate::pcb::configure_recycle_shards(nw);
        let biz_wheels = (0..nw)
            .map(|_| {
                CachePadded(BizWheelShard {
                    wheel: Mutex::new(HierarchicalWheel::new()),
                    count: AtomicUsize::new(0),
                })
            })
            .collect::<Vec<_>>()
            .into_boxed_slice();
        let remote_queues = (0..nw)
            .map(|_| {
                CachePadded(WorkerRemoteQueues {
                    ext_high: Injector::new(),
                    ext_normal: Injector::new(),
                    remote_cancels: Injector::new(),
                    signal_chunks: Injector::new(),
                })
            })
            .collect::<Vec<_>>()
            .into_boxed_slice();
        let idle_words = nw.div_ceil(usize::BITS as usize);
        let idle_bits = (0..idle_words)
            .map(|_| AtomicUsize::new(0))
            .collect::<Vec<_>>()
            .into_boxed_slice();

        let shared = Arc::new(SharedRuntime {
            table: ProcessTable::new_with_workers(config.max_processes, nw),
            atoms: AtomPidTable::new(),
            groups: ProcessGroups::new(),
            config,
            stopped: AtomicBool::new(false),
            next_ref: AtomicU64::new(1),
            next_affinity: AtomicUsize::new(0),
            biz_timer_total: AtomicUsize::new(0),
            biz_wheels,
            remote_queues,
            high_stealers: OnceLock::new(),
            normal_stealers: OnceLock::new(),
            threads: OnceLock::new(),
            parked_count: CachePadded(AtomicUsize::new(0)),
            idle_bits: CachePadded(idle_bits),
            has_io_hook: AtomicBool::new(false),
            io_hook_version: AtomicU64::new(0),
            io_hook: Mutex::new(None),
            engine_ctx: std::sync::atomic::AtomicPtr::new(std::ptr::null_mut()),
        });

        let mut high_workers = Vec::with_capacity(nw);
        let mut normal_workers = Vec::with_capacity(nw);
        let mut high_stealers = Vec::with_capacity(nw);
        let mut normal_stealers = Vec::with_capacity(nw);
        for _ in 0..nw {
            let hw = Worker::new_fifo();
            let nw_q = Worker::new_fifo();
            high_stealers.push(hw.stealer());
            normal_stealers.push(nw_q.stealer());
            high_workers.push(hw);
            normal_workers.push(nw_q);
        }
        let _ = shared.high_stealers.set(high_stealers);
        let _ = shared.normal_stealers.set(normal_stealers);

        let mut workers = Vec::with_capacity(nw);
        for (idx, (hw, nwq)) in high_workers
            .into_iter()
            .zip(normal_workers)
            .enumerate()
        {
            let ctx = Arc::clone(&shared);
            let jh = thread::Builder::new()
                .name(format!("cel-proc-{idx}"))
                .spawn(move || proc_worker_loop(idx, hw, nwq, ctx))
                .expect("spawn cel-proc worker");
            workers.push(jh);
        }
        let _ = shared
            .threads
            .set(workers.iter().map(|j| j.thread().clone()).collect());

        Self {
            handle: ProcHandle { shared },
            workers,
        }
    }

    #[inline]
    pub fn handle(&self) -> ProcHandle {
        self.handle.clone()
    }

    pub fn shutdown(&mut self) {
        if self.handle.shared.stopped.swap(true, Ordering::AcqRel) {
            return;
        }
        if let Some(threads) = self.handle.shared.threads.get() {
            for t in threads {
                t.unpark();
            }
        }
        if let Some(weak) = self
            .handle
            .shared
            .io_hook
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            if let Some(h) = weak.upgrade() {
                h.wake();
            }
        }
        let cur_id = thread::current().id();
        for w in self.workers.drain(..) {
            if w.thread().id() != cur_id {
                let _ = w.join();
            }
        }
    }
}

impl Drop for ProcRuntime {
    fn drop(&mut self) {
        self.shutdown();
    }
}

impl std::ops::Deref for ProcRuntime {
    type Target = ProcHandle;
    #[inline]
    fn deref(&self) -> &Self::Target {
        &self.handle
    }
}

impl ProcHandle {
    #[inline]
    pub fn wake_pid(&self, pid: Pid) -> bool {
        let Some(slot) = self.shared.table.resolve(pid) else {
            return false;
        };
        self.shared.notify_slot(pid.slot_index(), slot, None);
        true
    }

    #[inline]
    pub fn live_processes(&self) -> usize {
        self.shared.table.live_count()
    }

    #[inline]
    pub fn resident_table_bytes(&self) -> usize {
        self.shared.table.resident_table_bytes()
    }

    #[inline]
    pub fn set_engine_context(&self, ptr: *mut ()) {
        self.shared.engine_ctx.store(ptr, Ordering::Release);
    }

    /// Spawn a PCB-native process writing directly into `ProcessSlot` (`16`-word `inline_frame`,
    /// `0` `InlineCell` / `Arc<EngineShared>` duplication!).
    ///
    /// # Safety
    /// `resume_fn` must properly initialize and drop any state stored in `slot` when called with `ctx_ptr == null`.
    pub unsafe fn spawn_raw_pcb(
        &self,
        initial_flags: u32,
        cold_parent: Option<Option<Pid>>,
        atomic_peer: Option<(Pid, bool)>,
        want_monitor: bool,
        resume_fn: crate::pcb::JitResumeFn,
        init_slot: impl FnOnce(&ProcessSlot),
    ) -> Result<(Pid, Option<MonitorRef>), ProcError> {
        if self.shared.stopped.load(Ordering::Relaxed) {
            return Err(ProcError::Stopped);
        }
        let w_idx = self.shared.pick_worker_hint();
        let (pid, slot_ref) = self
            .shared
            .table
            .spawn_slot(w_idx as u16, initial_flags, cold_parent)
            .ok_or(ProcError::ProcessLimitReached)?;

        init_slot(slot_ref);
        unsafe {
            slot_ref.consumer_mut().resume_fn = Some(resume_fn);
        }

        let mut created_mref = None;
        let mut parent_already_dead = false;
        if let Some((peer, is_link)) = atomic_peer {
            if is_link {
                if !link_between(&self.shared, peer, pid) {
                    parent_already_dead = true;
                }
            } else if want_monitor {
                created_mref = Some(monitor_between(&self.shared, peer, pid));
            }
        }

        if parent_already_dead {
            slot_ref
                .flags
                .fetch_or(FLAG_EXITING | FLAG_NOTIFIED, Ordering::AcqRel);
            if let Some(c) = slot_ref.get_or_init_cold() {
                c.lock().exit_reason = Some(ExitReason::Noproc);
            }
        }

        let high = (initial_flags & FLAG_SYS_PRIO) != 0 || parent_already_dead;
        self.shared
            .schedule_claimed_slot(pid.slot_index(), slot_ref, high, None);
        Ok((pid, created_mref))
    }

    pub fn attach_io_hook(&self, hook: std::sync::Weak<dyn IdlePollHook>) {
        *self
            .shared
            .io_hook
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(hook);
        self.shared.io_hook_version.fetch_add(1, Ordering::AcqRel);
        self.shared.has_io_hook.store(true, Ordering::SeqCst);
        if let Some(threads) = self.shared.threads.get() {
            for t in threads {
                t.unpark();
            }
        }
    }

    #[inline]
    pub fn wake_idle_for_io(&self, shard_hint: usize) {
        let n = self.shared.worker_count();
        if n == 0 {
            return;
        }
        let w = shard_hint % n;
        let self_id = (&*self.shared as *const SharedRuntime) as usize;
        if let Ok(Some((id, cur_w, ..))) = ACTIVE_PROC_WORKER.try_with(|c| c.get()) {
            if id == self_id && cur_w == w {
                return;
            }
        }
        if self.shared.parked_count.0.load(Ordering::Acquire) == 0 {
            return;
        }
        let bpw = usize::BITS as usize;
        let mask = 1usize << (w % bpw);
        if (self.shared.idle_bits.0[w / bpw].load(Ordering::Acquire) & mask) != 0 {
            self.shared.wake_worker(w);
        }
    }

    /// Spawn a zero-heap inline-frame process (`cold == null` if virgin slot; reused in-place if recycled).
    pub fn spawn_stateful<S, F>(&self, init: S, step: F) -> Result<Pid, ProcError>
    where
        S: Send + 'static,
        F: FnMut(&mut S, &mut ProcContext<'_>) -> StepOutcome + Send + 'static,
    {
        self.spawn_inner(init, step, 0, None, None, false)
            .map(|(pid, _)| pid)
    }

    pub fn spawn_linkable<S, F>(&self, init: S, step: F) -> Result<Pid, ProcError>
    where
        S: Send + 'static,
        F: FnMut(&mut S, &mut ProcContext<'_>) -> StepOutcome + Send + 'static,
    {
        self.spawn_stateful(init, step)
    }

    /// Atomically `spawn_link(parent, init, step) -> Pid`, reusing persistent `ProcessCold` with 0 re-allocation!
    pub fn spawn_link<S, F>(&self, parent: Pid, init: S, step: F) -> Result<Pid, ProcError>
    where
        S: Send + 'static,
        F: FnMut(&mut S, &mut ProcContext<'_>) -> StepOutcome + Send + 'static,
    {
        self.spawn_inner(init, step, 0, Some(Some(parent)), Some((parent, true)), false)
            .map(|(pid, _)| pid)
    }

    /// Atomically `spawn_monitor(observer, init, step) -> (Pid, MonitorRef)`.
    pub fn spawn_monitor<S, F>(
        &self,
        observer: Pid,
        init: S,
        step: F,
    ) -> Result<(Pid, MonitorRef), ProcError>
    where
        S: Send + 'static,
        F: FnMut(&mut S, &mut ProcContext<'_>) -> StepOutcome + Send + 'static,
    {
        let (pid, mref_opt) =
            self.spawn_inner(init, step, 0, Some(None), Some((observer, false)), true)?;
        Ok((pid, mref_opt.expect("monitor ref created")))
    }

    /// Spawn a stateful VM `behaviour(gen_server)` process with `FLAG_GEN_SERVER` and `parent`.
    pub fn spawn_gs_stateful<S, F>(
        &self,
        parent: Option<Pid>,
        link_to_parent: bool,
        want_monitor: bool,
        init: S,
        step: F,
    ) -> Result<(Pid, Option<MonitorRef>), ProcError>
    where
        S: Send + 'static,
        F: FnMut(&mut S, &mut ProcContext<'_>) -> StepOutcome + Send + 'static,
    {
        let atomic_peer = if link_to_parent {
            parent.map(|p| (p, true))
        } else if want_monitor {
            parent.map(|p| (p, false))
        } else {
            None
        };
        let cold_req = if parent.is_some() || link_to_parent || want_monitor {
            Some(parent)
        } else {
            None
        };
        self.spawn_inner(
            init,
            step,
            FLAG_GEN_SERVER,
            cold_req,
            atomic_peer,
            want_monitor,
        )
    }

    /// Spawn a compile-time monomorphized `behaviour(gen_server)` process.
    pub fn spawn_gen_server<G: GenServer>(
        &self,
        parent: Option<Pid>,
        link_to_parent: bool,
        arg: G::InitArg,
    ) -> Result<Pid, ProcError> {
        let cold_req = parent.map(Some);
        let bind = parent.filter(|_| link_to_parent).map(|p| (p, true));
        let machine = GenServerMachine::<G>::new(arg);
        self.spawn_inner(
            machine,
            |m, ctx| m.step(ctx),
            FLAG_GEN_SERVER,
            cold_req,
            bind,
            false,
        )
        .map(|(pid, _)| pid)
    }

    fn spawn_inner<S, F>(
        &self,
        init: S,
        step: F,
        initial_flags: u32,
        cold_parent: Option<Option<Pid>>,
        atomic_peer: Option<(Pid, bool)>,
        want_monitor: bool,
    ) -> Result<(Pid, Option<MonitorRef>), ProcError>
    where
        S: Send + 'static,
        F: FnMut(&mut S, &mut ProcContext<'_>) -> StepOutcome + Send + 'static,
    {
        if self.shared.stopped.load(Ordering::Relaxed) {
            return Err(ProcError::Stopped);
        }
        let w_idx = self.shared.pick_worker_hint();
        let (pid, slot_ref) = self
            .shared
            .table
            .spawn_slot(w_idx as u16, initial_flags, cold_parent)
            .ok_or(ProcError::ProcessLimitReached)?;

        unsafe { install_behavior_in_slot(slot_ref, init, step) };

        let mut created_mref = None;
        let mut parent_already_dead = false;
        if let Some((peer, is_link)) = atomic_peer {
            if is_link {
                if !link_between(&self.shared, peer, pid) {
                    parent_already_dead = true;
                }
            } else if want_monitor {
                created_mref = Some(monitor_between(&self.shared, peer, pid));
            }
        }

        if parent_already_dead {
            slot_ref
                .flags
                .fetch_or(FLAG_EXITING | FLAG_NOTIFIED, Ordering::AcqRel);
            if let Some(c) = slot_ref.get_or_init_cold() {
                c.lock().exit_reason = Some(ExitReason::Noproc);
            }
        }

        let high = (initial_flags & FLAG_SYS_PRIO) != 0 || parent_already_dead;
        self.shared
            .schedule_claimed_slot(pid.slot_index(), slot_ref, high, None);
        Ok((pid, created_mref))
    }

    #[inline]
    pub fn set_max_mailbox_len(&self, target: Pid, max_len: u32) -> bool {
        let Some(dst) = self.shared.table.resolve(target) else {
            return false;
        };
        unsafe {
            (*dst.frame.get())
                .max_mailbox_len
                .store(max_len, Ordering::Relaxed);
        }
        true
    }

    #[inline]
    pub fn send<T: Send + 'static>(&self, target: Pid, msg: T) -> bool {
        let Some(dst) = self.shared.table.resolve(target) else {
            return false;
        };
        let target_gen = target.generation();
        match dst.push_envelope_for_gen(target_gen, 0, Envelope::user_info(Pid::INVALID, msg)) {
            Ok((qlen, _)) => {
                let max_len = dst.max_mailbox_len_relaxed();
                if max_len > 0 && qlen > max_len {
                    self.shared.trigger_force_exit(
                        target.slot_index(),
                        dst,
                        target_gen,
                        ExitReason::MailboxOverflow,
                        false,
                    );
                    false
                } else {
                    self.shared.notify_slot(target.slot_index(), dst, None);
                    true
                }
            }
            Err(_) => false,
        }
    }

    #[inline]
    pub fn send_envelope_with_kib(&self, target: Pid, extra_kib: u32, env: Envelope) -> bool {
        let Some(dst) = self.shared.table.resolve(target) else {
            return false;
        };
        let target_gen = target.generation();
        match dst.push_envelope_for_gen(target_gen, extra_kib, env) {
            Ok((qlen, _qbytes_kib)) => {
                let max_len = dst.max_mailbox_len_relaxed();
                if max_len > 0 && qlen > max_len {
                    self.shared.trigger_force_exit(
                        target.slot_index(),
                        dst,
                        target_gen,
                        ExitReason::MailboxOverflow,
                        false,
                    );
                    false
                } else {
                    self.shared.notify_slot(target.slot_index(), dst, None);
                    true
                }
            }
            Err(_) => false,
        }
    }

    #[inline]
    pub fn pin_home_worker(&self, pid: Pid, worker_hint: usize) {
        let nw = self.shared.worker_count();
        if nw == 0 {
            return;
        }
        let Some(dst) = self.shared.table.resolve(pid) else {
            return;
        };
        if (dst.generation.load(Ordering::Acquire) & GEN_MASK) != pid.generation() {
            return;
        }
        dst.home_worker
            .store((worker_hint % nw) as u16, Ordering::Relaxed);
    }

    #[inline]
    pub fn notify_io_ready(&self, pid: Pid) -> bool {
        let Some(dst) = self.shared.table.resolve(pid) else {
            return false;
        };
        if (dst.generation.load(Ordering::Acquire) & GEN_MASK) != pid.generation() {
            return false;
        }
        if ACTIVE_IO_POLL.try_with(|c| c.get()).unwrap_or(false) {
            let self_id = (&*self.shared as *const SharedRuntime) as usize;
            if let Ok(Some((id, w_idx, ..))) = ACTIVE_PROC_WORKER.try_with(|c| c.get()) {
                if id == self_id {
                    dst.home_worker.store(w_idx as u16, Ordering::Relaxed);
                }
            }
        }
        self.shared.notify_slot(pid.slot_index(), dst, None);
        true
    }

    #[inline]
    pub fn cast<G: GenServer>(&self, server: Pid, variant_tag: u16, msg: G::Cast) -> bool {
        let Some(dst) = self.shared.table.resolve(server) else {
            return false;
        };
        let target_gen = server.generation();
        match dst.push_envelope_for_gen(target_gen, 0, Envelope::gen_cast(variant_tag, msg)) {
            Ok((qlen, _)) => {
                let max_len = dst.max_mailbox_len_relaxed();
                if max_len > 0 && qlen > max_len {
                    self.shared.trigger_force_exit(
                        server.slot_index(),
                        dst,
                        target_gen,
                        ExitReason::MailboxOverflow,
                        false,
                    );
                    false
                } else {
                    self.shared.notify_slot(server.slot_index(), dst, None);
                    true
                }
            }
            Err(_) => false,
        }
    }

    #[inline]
    pub fn reply_to<R: Send + 'static>(&self, from: From<R>, val: R) -> bool {
        reply_to_shared(&self.shared, from, val, None)
    }

    /// Synchronous host-to-process `gen_server:call` with explicit bounded `Duration` timeout
    /// and immediate `CallError::ServerExited(reason)` notification if `server` dies mid-call!
    pub fn call_from_host_timeout<Req: Send + 'static, Resp: Send + 'static>(
        &self,
        server: Pid,
        variant_tag: u16,
        req: Req,
        timeout: Duration,
    ) -> Result<Resp, CallError> {
        let ms = timeout
            .as_millis()
            .clamp(0, (TIMEOUT_INFINITY - 1) as u128) as u64;
        self.call_from_host(server, variant_tag, req, Timeout::Ms(ms))
    }

    pub fn call_from_host<Req: Send + 'static, Resp: Send + 'static>(
        &self,
        server: Pid,
        variant_tag: u16,
        req: Req,
        timeout: Timeout,
    ) -> Result<Resp, CallError> {
        if self.shared.table.resolve(server).is_none() {
            return Err(CallError::Noproc);
        }
        let (tx, rx) = std::sync::mpsc::sync_channel::<Result<Resp, CallError>>(1);
        enum HostCallState<Req, Resp> {
            Start {
                req: Option<Req>,
                tx: std::sync::mpsc::SyncSender<Result<Resp, CallError>>,
            },
            Waiting {
                token: u64,
                mref: Option<MonitorRef>,
                tx: std::sync::mpsc::SyncSender<Result<Resp, CallError>>,
            },
            Done,
        }
        let init = HostCallState::Start {
            req: Some(req),
            tx: tx.clone(),
        };
        let waiter = self.spawn_stateful(init, move |st, ctx| match st {
            HostCallState::Start { req, tx } => {
                let r = req.take().unwrap();
                let (token, mut mref) = match ctx.start_gen_call_monitored(server, variant_tag, r) {
                    Ok(pair) => pair,
                    Err(ExitReason::Noproc) => {
                        let _ = tx.send(Err(CallError::Noproc));
                        *st = HostCallState::Done;
                        return StepOutcome::Exited {
                            reason: ExitReason::Normal,
                            reds_used: ctx.reds_used(),
                        };
                    }
                    Err(reason) => {
                        let _ = tx.send(Err(CallError::ServerExited(reason)));
                        *st = HostCallState::Done;
                        return StepOutcome::Exited {
                            reason: ExitReason::Normal,
                            reds_used: ctx.reds_used(),
                        };
                    }
                };
                match ctx.poll_gen_call_monitored::<Resp>(token, &mut mref, timeout) {
                    CallPoll::Ready(resp) => {
                        let _ = tx.send(Ok(resp));
                        *st = HostCallState::Done;
                        StepOutcome::Exited {
                            reason: ExitReason::Normal,
                            reds_used: ctx.reds_used(),
                        }
                    }
                    CallPoll::TimedOut => {
                        let _ = tx.send(Err(CallError::Timeout));
                        *st = HostCallState::Done;
                        StepOutcome::Exited {
                            reason: ExitReason::Normal,
                            reds_used: ctx.reds_used(),
                        }
                    }
                    CallPoll::ServerExited(reason) => {
                        let _ = tx.send(Err(CallError::ServerExited(reason)));
                        *st = HostCallState::Done;
                        StepOutcome::Exited {
                            reason: ExitReason::Normal,
                            reds_used: ctx.reds_used(),
                        }
                    }
                    CallPoll::Park(ms) => {
                        let tx_clone = tx.clone();
                        *st = HostCallState::Waiting {
                            token,
                            mref,
                            tx: tx_clone,
                        };
                        StepOutcome::WaitCall {
                            timeout_ms: ms,
                            reds_used: ctx.reds_used(),
                        }
                    }
                }
            }
            HostCallState::Waiting { token, mref, tx } => {
                let tok = *token;
                match ctx.poll_gen_call_monitored::<Resp>(tok, mref, timeout) {
                    CallPoll::Ready(resp) => {
                        let _ = tx.send(Ok(resp));
                        *st = HostCallState::Done;
                        StepOutcome::Exited {
                            reason: ExitReason::Normal,
                            reds_used: ctx.reds_used(),
                        }
                    }
                    CallPoll::TimedOut => {
                        let _ = tx.send(Err(CallError::Timeout));
                        *st = HostCallState::Done;
                        StepOutcome::Exited {
                            reason: ExitReason::Normal,
                            reds_used: ctx.reds_used(),
                        }
                    }
                    CallPoll::ServerExited(reason) => {
                        let _ = tx.send(Err(CallError::ServerExited(reason)));
                        *st = HostCallState::Done;
                        StepOutcome::Exited {
                            reason: ExitReason::Normal,
                            reds_used: ctx.reds_used(),
                        }
                    }
                    CallPoll::Park(ms) => StepOutcome::WaitCall {
                        timeout_ms: ms,
                        reds_used: ctx.reds_used(),
                    },
                }
            }
            HostCallState::Done => StepOutcome::Exited {
                reason: ExitReason::Normal,
                reds_used: 1,
            },
        });
        let Ok(waiter_pid) = waiter else {
            return Err(CallError::Noproc);
        };
        match timeout {
            Timeout::Infinity => rx.recv().unwrap_or(Err(CallError::Timeout)),
            Timeout::Ms(ms) => {
                // Host-side safety deadline guard (`ms + 250ms` slack over in-VM `recv_wheel` expiry).
                match rx.recv_timeout(Duration::from_millis(ms.saturating_add(250))) {
                    Ok(res) => res,
                    Err(_) => {
                        self.exit(Pid::INVALID, waiter_pid, ExitReason::Kill);
                        Err(CallError::Timeout)
                    }
                }
            }
        }
    }

    pub fn exit(&self, from: Pid, target: Pid, reason: ExitReason) {
        self.shared.deliver_exit_signal(from, target, reason, false);
    }

    pub fn link(&self, a: Pid, b: Pid) -> bool {
        link_between(&self.shared, a, b)
    }

    pub fn unlink(&self, a: Pid, b: Pid) {
        unlink_between(&self.shared, a, b);
    }

    pub fn monitor(&self, observer: Pid, target: Pid) -> MonitorRef {
        monitor_between(&self.shared, observer, target)
    }

    pub fn demonitor(&self, observer: Pid, mref: MonitorRef) -> bool {
        demonitor_between(&self.shared, observer, mref)
    }

    pub fn send_after<T: Send + 'static>(
        &self,
        delay_ms: u64,
        target: Pid,
        msg: T,
    ) -> Result<TimerRef, ProcError> {
        let w = self.shared.pick_worker_hint();
        schedule_biz_timer(
            &self.shared,
            w,
            delay_ms,
            target,
            Envelope::user_info(Pid::INVALID, msg),
        )
    }

    pub fn cancel_timer(&self, tref: TimerRef) -> bool {
        cancel_biz_timer(&self.shared, tref)
    }

    pub fn read_timer(&self, tref: TimerRef) -> Option<u64> {
        read_biz_timer(&self.shared, tref)
    }

    pub fn register(&self, atom_id: u32, pid: Pid) -> bool {
        let Some(slot) = self.shared.table.resolve(pid) else {
            return false;
        };
        let Some(cold) = slot.get_or_init_cold() else {
            return false;
        };
        let mut g = cold.lock();
        if !g.is_live_for(pid.generation()) || g.registered_name.is_some() {
            return false;
        }
        if self.shared.atoms.register(atom_id, pid) {
            g.registered_name = Some(atom_id);
            true
        } else {
            false
        }
    }

    pub fn whereis(&self, atom_id: u32) -> Option<Pid> {
        let pid = self.shared.atoms.whereis(atom_id)?;
        self.shared.table.resolve(pid).map(|_| pid)
    }

    pub fn pg_join(&self, scope: u32, group: impl Into<String>, pid: Pid) -> bool {
        let Some(slot) = self.shared.table.resolve(pid) else {
            return false;
        };
        let Some(cold) = slot.get_or_init_cold() else {
            return false;
        };
        let grp = group.into();
        {
            let mut g = cold.lock();
            if !g.is_live_for(pid.generation()) {
                return false;
            }
            if !g
                .joined_groups
                .iter()
                .any(|(s, existing)| *s == scope && existing == &grp)
            {
                g.joined_groups.push((scope, grp.clone()));
            }
        }
        self.shared.groups.join(scope, grp, pid);
        true
    }

    pub fn pg_members(&self, scope: u32, group: &str) -> Arc<Vec<Pid>> {
        self.shared.groups.get_members(scope, group)
    }

    pub fn pg_leave(&self, scope: u32, group: &str, pid: Pid) -> bool {
        self.shared.groups.leave_once(scope, group, pid)
    }

    pub fn pg_which_groups(&self, scope: u32) -> Vec<String> {
        self.shared.groups.which_groups(scope)
    }

    /// Broadcast a shared CoW/Arc-backed payload to all current members of `(scope, group)`
    /// by cloning from a pre-loaded RCU member snapshot (`O(N)` sends, 0 group-table lock).
    pub fn pg_broadcast<T: Clone + Send + 'static>(&self, scope: u32, group: &str, payload: T) -> usize {
        let members = self.pg_members(scope, group);
        let mut delivered = 0usize;
        let len = members.len();
        if len == 0 {
            return 0;
        }
        let mut opt_last = Some(payload);
        for (idx, &pid) in members.iter().enumerate() {
            let item = if idx + 1 == len {
                opt_last.take().unwrap()
            } else {
                opt_last.as_ref().unwrap().clone()
            };
            if self.send(pid, item) {
                delivered += 1;
            }
        }
        delivered
    }

    pub fn attach_owned_resource(
        &self,
        owner: Pid,
        resource_id: u64,
        on_exit: fn(u64, Pid, &ExitReason),
    ) -> bool {
        let Some(slot) = self.shared.table.resolve(owner) else {
            on_exit(resource_id, owner, &ExitReason::Noproc);
            return false;
        };
        let Some(cold) = slot.get_or_init_cold() else {
            on_exit(resource_id, owner, &ExitReason::Noproc);
            return false;
        };
        let mut g = cold.lock();
        if !g.is_live_for(owner.generation())
            || (slot.generation.load(Ordering::Acquire) & GEN_MASK) != owner.generation()
            || (slot.flags.load(Ordering::Acquire) & FLAG_EXITING) != 0
        {
            drop(g);
            on_exit(resource_id, owner, &ExitReason::Noproc);
            return false;
        }
        g.owned_resources.push(OwnedResource {
            id: resource_id,
            on_exit,
        });
        true
    }

    pub fn detach_owned_resource(&self, owner: Pid, resource_id: u64) -> bool {
        let Some(slot) = self.shared.table.resolve(owner) else {
            return false;
        };
        let ptr = slot.cold.load(Ordering::Acquire);
        if ptr.is_null() {
            return false;
        }
        let cold = unsafe { &*ptr };
        let mut g = cold.lock();
        if !g.is_live_for(owner.generation()) {
            return false;
        }
        if let Some(pos) = g.owned_resources.iter().position(|r| r.id == resource_id) {
            g.owned_resources.swap_remove(pos);
            true
        } else {
            false
        }
    }

    pub fn process_info(&self, pid: Pid) -> Option<ProcessInfo> {
        let slot = self.shared.table.resolve(pid)?;
        let f = slot.flags.load(Ordering::Acquire);
        Some(ProcessInfo {
            pid,
            state: f & STATE_MASK,
            trap_exit: (f & FLAG_TRAP_EXIT) != 0,
            approx_qlen: (slot.approx_qlen.load(Ordering::Relaxed) as i32).max(0) as u32,
            approx_qbytes_kib: (slot.approx_qbytes_kib_relaxed() as i32).max(0) as u32,
            reductions_total: slot.reductions_total_relaxed(),
            home_worker: slot.home_worker.load(Ordering::Relaxed),
            save_skipped_len: slot.save_skipped_len_relaxed(),
            heap_bytes: slot.heap_bytes_relaxed(),
        })
    }

    pub fn typed<M>(pid: Pid) -> TypedPid<M> {
        TypedPid::from_untyped(pid)
    }
}
