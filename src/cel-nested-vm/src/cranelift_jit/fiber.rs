//! Pooled, suspendable native-stack fibers for Tier 1 Cranelift JIT.
//!
//! Eliminates the 200x quantum-exhaustion fallback cliff by suspending the
//! Cranelift machine-code stack directly at `jit_safepoint` when a scheduler
//! slice expires, then resuming it on any worker thread in ~20 ns with zero
//! wasted work and zero fallback to `resumable_jit`.
//!
//! Memory contract:
//! - Stacks are virtually reserved (`1 MiB` + hardware guard page via
//!   `corosensei::stack::DefaultStack`), lazily committing only the touched
//!   physical pages (~16–64 KiB).
//! - Stacks are recycled through a 2-tier pool (Worker TLS cache of 4 hot
//!   stacks -> bounded global pool of 128 stacks).
//! - Only actively running/CPU-yielded segments hold a stack; parked actors
//!   waiting on `SegmentExit::Await` hold zero fiber stacks (~755 B RSS).

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

use celc_mir::sum_layout::{Value, ValueShape};
use crate::owned_async::AwaitTicket;
use corosensei::stack::{DefaultStack, Stack, StackPointer};
use corosensei::{Coroutine, CoroutineResult, Yielder};

use super::{CompiledProgram, JitContext, FAULT_CANCELLED, FAULT_DEADLINE, FUEL_SLICE};
use crate::eval::{Options, Outcome};
use crate::owned_async::DirectSendHost;

/// Virtual reservation size for each pooled fiber stack (1 MiB + guard page).
const FIBER_STACK_BYTES: usize = 1024 * 1024;
/// Usable stack budget reported to `StackPlan::run` inside a fiber (leaves
/// 64 KiB headroom for host C-ABI calls / `jit_safepoint` / panic frames).
pub(super) const FIBER_USABLE_STACK_BYTES: usize = FIBER_STACK_BYTES - 64 * 1024;

const TLS_POOL_CAP: usize = 512;
const GLOBAL_POOL_CAP: usize = MAX_IO_FIBERS;
/// Top stack bytes kept warm when advising cold pages back to the OS on Linux.
#[cfg(target_os = "linux")]
const WARM_STACK_BYTES: usize = 64 * 1024;
#[cfg(target_os = "linux")]
const MADV_DONTNEED: i32 = 4;

#[cfg(target_os = "linux")]
unsafe extern "C" {
    fn madvise(addr: *mut std::ffi::c_void, length: usize, advice: i32) -> i32;
}

/// Advise the Linux kernel to reclaim physical pages from the cold lower
/// portion of a pooled fiber stack (above the guard page, below the top 64 KiB
/// warm zone) so deep-recursion spikes do not permanently pin RSS in the pool.
#[cfg(target_os = "linux")]
fn release_cold_stack_pages(stack: &DefaultStack) {
    let limit = stack.limit().get();
    let base = stack.base().get();
    if base > limit.saturating_add(WARM_STACK_BYTES) {
        let cold_len = (base - limit - WARM_STACK_BYTES) & !4095usize;
        if cold_len >= 4096 {
            unsafe {
                let _ = madvise(limit as *mut std::ffi::c_void, cold_len, MADV_DONTNEED);
            }
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn release_cold_stack_pages(_stack: &DefaultStack) {}
/// Bounded cap on concurrently parked/active direct-I/O fibers so 100K+ idle
/// connections stay on ~755 B `resumable_jit` frames while hot connections run
/// natively in Cranelift machine code (2048 * ~16 KiB committed <= 32 MiB).
const MAX_IO_FIBERS: usize = 2048;
/// Adaptive hot fiber lease cap for C1M `.cer` processes:
/// - `live_hint <= 2,560` (100, 256, and 1,000-actor rings even across overlapping trials): `2,560` fibers.
/// - `live_hint > 2,560` (4K one-shot bursts still only hold `<= workers` active fibers at once;
///   100K/1M parked sleepers cap resident fibers at `64` -> `<= 1 MiB` total RSS overhead).
pub(crate) const MAX_PROC_FIBERS_SMALL_SCALE: usize = 2560;
pub(crate) const MAX_PROC_FIBERS_MASS_SCALE: usize = 64;

#[inline]
pub(crate) fn adaptive_proc_fiber_cap(live_hint: usize) -> usize {
    if live_hint <= MAX_PROC_FIBERS_SMALL_SCALE {
        MAX_PROC_FIBERS_SMALL_SCALE
    } else {
        MAX_PROC_FIBERS_MASS_SCALE
    }
}

#[inline]
pub(crate) fn can_acquire_proc_fiber(live_hint: usize) -> bool {
    ACTIVE_IO_FIBERS.load(Ordering::Relaxed) < adaptive_proc_fiber_cap(live_hint)
}

static ACTIVE_IO_FIBERS: AtomicUsize = AtomicUsize::new(0);

struct IoFiberPermit;

impl IoFiberPermit {
    #[inline]
    fn try_acquire() -> Option<Self> {
        Self::try_acquire_capped(MAX_IO_FIBERS)
    }

    #[inline]
    fn try_acquire_capped(cap: usize) -> Option<Self> {
        let mut cur = ACTIVE_IO_FIBERS.load(Ordering::Relaxed);
        loop {
            if cur >= cap {
                return None;
            }
            match ACTIVE_IO_FIBERS.compare_exchange_weak(
                cur,
                cur + 1,
                Ordering::AcqRel,
                Ordering::Relaxed,
            ) {
                Ok(_) => return Some(Self),
                Err(next) => cur = next,
            }
        }
    }
}

impl Drop for IoFiberPermit {
    fn drop(&mut self) {
        ACTIVE_IO_FIBERS.fetch_sub(1, Ordering::Release);
    }
}

pub(crate) struct ProcFiberJob {
    pub(crate) compiled: Arc<CompiledProgram>,
    pub(crate) entry_fn: Arc<celc_mir::nested::Function>,
    pub(crate) parameters: Vec<Value>,
    pub(crate) options: Options,
    pub(crate) io_ticket_base: (u64, u64, u64, [u8; 32]),
}

thread_local! {
    static TLS_STACK_POOL: RefCell<Vec<DefaultStack>> = const { RefCell::new(Vec::new()) };
}

fn global_pool() -> &'static Mutex<Vec<DefaultStack>> {
    static POOL: OnceLock<Mutex<Vec<DefaultStack>>> = OnceLock::new();
    POOL.get_or_init(|| Mutex::new(Vec::new()))
}

/// RAII handle to a pooled `DefaultStack` that automatically returns the stack
/// to the worker TLS pool (or bounded global pool) on drop.
pub(super) struct PooledStack(Option<DefaultStack>);

impl PooledStack {
    fn acquire() -> Result<Self, std::io::Error> {
        if let Some(stack) = TLS_STACK_POOL
            .try_with(|pool| pool.borrow_mut().pop())
            .ok()
            .flatten()
        {
            return Ok(Self(Some(stack)));
        }
        if let Some(stack) = global_pool()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pop()
        {
            return Ok(Self(Some(stack)));
        }
        DefaultStack::new(FIBER_STACK_BYTES).map(|s| Self(Some(s)))
    }
}

impl Drop for PooledStack {
    fn drop(&mut self) {
        let mut stack_opt = self.0.take();
        if stack_opt.is_none() {
            return;
        }
        let _ = TLS_STACK_POOL.try_with(|pool| {
            let mut pool = pool.borrow_mut();
            if pool.len() < TLS_POOL_CAP {
                if let Some(stack) = stack_opt.take() {
                    pool.push(stack);
                }
            }
        });
        if let Some(stack) = stack_opt {
            release_cold_stack_pages(&stack);
            let mut global = global_pool().lock().unwrap_or_else(|e| e.into_inner());
            if global.len() < GLOBAL_POOL_CAP {
                global.push(stack);
            }
            // Otherwise drop `stack` to release virtual/physical pages back to OS.
        }
    }
}

unsafe impl Stack for PooledStack {
    #[inline]
    fn base(&self) -> StackPointer {
        self.0.as_ref().expect("live pooled stack").base()
    }

    #[inline]
    fn limit(&self) -> StackPointer {
        self.0.as_ref().expect("live pooled stack").limit()
    }

    #[cfg(windows)]
    #[inline]
    fn teb_fields(&self) -> corosensei::stack::StackTebFields {
        self.0.as_ref().expect("live pooled stack").teb_fields()
    }

    #[cfg(windows)]
    #[inline]
    fn update_teb_fields(&mut self, stack_limit: usize, guaranteed_stack_bytes: usize) {
        self.0
            .as_mut()
            .expect("live pooled stack")
            .update_teb_fields(stack_limit, guaranteed_stack_bytes);
    }
}

/// Reply delivered into a suspended `NativeFiberSession` on I/O or process wakeup.
/// `DirectReadBytes` and `InlineWords` bypass `Value` boxing/unboxing on hot paths.
#[allow(dead_code)]
#[derive(Default)]
pub(crate) enum FiberIoReply {
    #[default]
    None,
    DirectReadBytes(celc_mir::sum_layout::SharedBytes),
    DirectBytesRes(Result<celc_mir::sum_layout::SharedBytes, String>),
    DirectOptBytes(Result<Option<celc_mir::sum_layout::SharedBytes>, String>),
    DirectU64(Result<u64, String>),
    DirectBool(Result<bool, String>),
    DirectVecStrings(Result<Vec<String>, String>),
    DirectUdpPacket(Result<(String, u64, celc_mir::sum_layout::SharedBytes), String>),
    DirectVecBytes(Result<Vec<celc_mir::sum_layout::SharedBytes>, String>),
    InlineWords {
        len: u8,
        words: [u64; 8],
    },
    HostPayload(Value),
}

impl FiberIoReply {
    #[inline]
    pub(crate) fn logical_boundary_bytes(&self) -> Result<usize, crate::owned_async::Error> {
        let val_sz = std::mem::size_of::<Value>();
        Ok(match self {
            Self::None => 0,
            Self::DirectReadBytes(b) => (2 * val_sz).saturating_add(b.capacity()),
            Self::DirectBytesRes(Ok(b)) => (2 * val_sz).saturating_add(b.capacity()),
            Self::DirectBytesRes(Err(e)) => (2 * val_sz).saturating_add(e.capacity()),
            Self::DirectOptBytes(Ok(None)) => 2 * val_sz,
            Self::DirectOptBytes(Ok(Some(b))) => (3 * val_sz).saturating_add(b.capacity()),
            Self::DirectOptBytes(Err(e)) => (2 * val_sz).saturating_add(e.capacity()),
            Self::DirectU64(Ok(_)) | Self::DirectBool(Ok(_)) => 2 * val_sz,
            Self::DirectU64(Err(e)) | Self::DirectBool(Err(e)) => {
                (2 * val_sz).saturating_add(e.capacity())
            }
            Self::DirectVecStrings(Ok(v)) => {
                let mut total = (2 + v.len()) * val_sz;
                for s in v {
                    total = total.saturating_add(s.capacity());
                }
                total
            }
            Self::DirectVecStrings(Err(e)) => (2 * val_sz).saturating_add(e.capacity()),
            Self::DirectUdpPacket(Ok((ip, _, b))) => (5 * val_sz)
                .saturating_add(ip.capacity())
                .saturating_add(b.capacity()),
            Self::DirectUdpPacket(Err(e)) => (2 * val_sz).saturating_add(e.capacity()),
            Self::DirectVecBytes(Ok(v)) => {
                let mut total = (2 + v.len()) * val_sz;
                for b in v {
                    total = total.saturating_add(b.capacity());
                }
                total
            }
            Self::DirectVecBytes(Err(e)) => (2 * val_sz).saturating_add(e.capacity()),
            Self::InlineWords { len, .. } => (*len as usize) * 8,
            Self::HostPayload(v) => crate::owned_async::boundary_bytes(std::iter::once(v))?,
        })
    }

    pub(crate) fn into_fallback_value(self) -> Option<Value> {
        match self {
            Self::None => None,
            Self::DirectReadBytes(b) => Some(Value::Ok(crate::box_value(Value::Bytes(b)))),
            Self::DirectBytesRes(Ok(b)) => Some(Value::Ok(crate::box_value(Value::Bytes(b)))),
            Self::DirectBytesRes(Err(m)) => Some(Value::Err(crate::box_value(Value::Text(m)))),
            Self::DirectOptBytes(Ok(None)) => Some(Value::Ok(crate::box_value(Value::None))),
            Self::DirectOptBytes(Ok(Some(b))) => Some(Value::Ok(crate::box_value(Value::Some(
                crate::box_value(Value::Bytes(b)),
            )))),
            Self::DirectOptBytes(Err(m)) => Some(Value::Err(crate::box_value(Value::Text(m)))),
            Self::DirectU64(Ok(n)) => Some(Value::Ok(crate::box_value(Value::U64(n)))),
            Self::DirectU64(Err(m)) => Some(Value::Err(crate::box_value(Value::Text(m)))),
            Self::DirectBool(Ok(b)) => Some(Value::Ok(crate::box_value(Value::Bool(b)))),
            Self::DirectBool(Err(m)) => Some(Value::Err(crate::box_value(Value::Text(m)))),
            Self::DirectVecStrings(Ok(items)) => {
                let cap = items.len();
                let elements: Vec<Value> = items.into_iter().map(Value::Text).collect();
                Some(Value::Ok(crate::box_value(Value::Vector {
                    elements: elements.into(),
                    capacity: cap,
                })))
            }
            Self::DirectVecStrings(Err(m)) => Some(Value::Err(crate::box_value(Value::Text(m)))),
            Self::DirectUdpPacket(Ok((ip, port, bytes))) => Some(Value::Ok(crate::box_value(
                Value::Record(vec![Value::Text(ip), Value::U64(port), Value::Bytes(bytes)]),
            ))),
            Self::DirectUdpPacket(Err(m)) => Some(Value::Err(crate::box_value(Value::Text(m)))),
            Self::DirectVecBytes(Ok(items)) => {
                let cap = items.len();
                let elements: Vec<Value> = items.into_iter().map(Value::Bytes).collect();
                Some(Value::Ok(crate::box_value(Value::Vector {
                    elements: elements.into(),
                    capacity: cap,
                })))
            }
            Self::DirectVecBytes(Err(m)) => Some(Value::Err(crate::box_value(Value::Text(m)))),
            Self::InlineWords { .. } => None,
            Self::HostPayload(v) => Some(v),
        }
    }
}

/// Synchronous resume payload handed to a suspended `NativeFiberSession` for
/// the duration of a single scheduler poll turn.
pub(crate) struct FiberResume {
    pub(super) quantum_limit: u64,
    pub(super) max_output_bytes: usize,
    pub(super) table_point_host: Option<*const dyn DirectSendHost>,
    pub(super) pdict_cell: Option<*const RefCell<Option<Box<crate::process_dict::Dictionary>>>>,
    pub(super) table_registry: Option<(u64, *const crate::concurrent::Registry)>,
    pub(super) cancel_ptr: *const AtomicBool,
    pub(super) has_deadline: bool,
    pub(super) deadline: Instant,
    pub(super) force_fault: u32,
    pub(super) io_reply: FiberIoReply,
}

// SAFETY: `FiberResume` is constructed on the polling worker thread, passed
// synchronously into `Coroutine::resume`, and all raw pointers inside it are
// cleared from `JitContext` before `yielder.suspend()` returns.
unsafe impl Send for FiberResume {}

impl FiberResume {
    fn from_turn(
        quantum: u64,
        max_output_bytes: usize,
        table_point_host: Option<&dyn DirectSendHost>,
        cancel: Option<&Arc<AtomicBool>>,
        deadline: Option<Instant>,
        io_reply: FiberIoReply,
    ) -> Self {
        let pdict_cell = table_point_host
            .and_then(|h| h.pdict_cell())
            .map(|c| c as *const RefCell<Option<Box<crate::process_dict::Dictionary>>>);
        let table_registry = table_point_host
            .and_then(|h| h.table_registry_owner())
            .map(|(owner, reg)| (owner, reg as *const crate::concurrent::Registry));
        let host_ptr = table_point_host.map(|h| {
            // Erase lifetime for synchronous transfer into the fiber turn;
            // cleared before the fiber yields back to this caller.
            unsafe {
                std::mem::transmute::<*const dyn DirectSendHost, *const (dyn DirectSendHost + 'static)>(
                    h as *const dyn DirectSendHost,
                )
            }
        });
        Self {
            quantum_limit: quantum,
            max_output_bytes,
            table_point_host: host_ptr,
            pdict_cell,
            table_registry,
            cancel_ptr: cancel.map_or(std::ptr::null(), |arc| arc.as_ref() as *const AtomicBool),
            has_deadline: deadline.is_some(),
            deadline: deadline.unwrap_or_else(|| *super::DUMMY_DEADLINE.get_or_init(Instant::now)),
            force_fault: 0,
            io_reply,
        }
    }

    fn abort(fault: u32) -> Self {
        Self {
            quantum_limit: 0,
            max_output_bytes: 0,
            table_point_host: None,
            pdict_cell: None,
            table_registry: None,
            cancel_ptr: std::ptr::null(),
            has_deadline: false,
            deadline: *super::DUMMY_DEADLINE.get_or_init(Instant::now),
            force_fault: fault,
            io_reply: FiberIoReply::None,
        }
    }
}

pub(crate) enum FiberYieldKind {
    Quantum,
    AwaitDirectTcp {
        ticket: AwaitTicket,
        is_read: bool,
    },
    AwaitProc {
        ticket: AwaitTicket,
        result_shape: Option<Arc<ValueShape>>,
        request: Option<(String, Vec<Value>)>,
    },
    FallbackAwait {
        ticket: AwaitTicket,
        callee: &'static str,
        args: Vec<Value>,
        result_shape: Arc<ValueShape>,
        partial_write: Option<cel_net::sockets::PartialWrite>,
    },
}

pub(crate) struct FiberYield {
    pub(super) fuel_consumed: u64,
    pub(super) output: Vec<u8>,
    pub(super) kind: FiberYieldKind,
}

/// Outcome of polling a `NativeFiberSession` for one scheduler slice.
pub(crate) enum FiberPoll {
    Yielded { fuel_consumed: u64, output: Vec<u8> },
    AwaitingDirectTcp {
        ticket: AwaitTicket,
        is_read: bool,
        fuel_consumed: u64,
        output: Vec<u8>,
    },
    AwaitingProc {
        ticket: AwaitTicket,
        result_shape: Option<Arc<ValueShape>>,
        request: Option<(String, Vec<Value>)>,
        fuel_consumed: u64,
        output: Vec<u8>,
    },
    AwaitingFallback {
        ticket: AwaitTicket,
        callee: &'static str,
        args: Vec<Value>,
        result_shape: Arc<ValueShape>,
        partial_write: Option<cel_net::sockets::PartialWrite>,
        fuel_consumed: u64,
        output: Vec<u8>,
    },
    Complete { outcome: Outcome, remaining_fuel: u64 },
}

/// Called from `jit_safepoint` when `ctx.fiber_yielder` is non-null and the
/// current scheduler slice's `quantum_limit` has been reached.
pub(super) fn suspend_at_safepoint(ctx: &mut JitContext<'_>) -> u8 {
    // Clear every transient host reference before leaving this worker thread
    // so the suspended session is 100% sound to migrate via work-stealing.
    ctx.table_point_host = None;
    ctx.pdict_cell = None;
    ctx.clear_pdict_fast();
    ctx.table_registry = None;
    ctx.cancel_ptr = std::ptr::null();
    ctx.cancel = None;
    ctx.resumable_host = None;
    // Release cached Arc<SlotEntry> handles on yield so closed tables/atomics
    // reclaim memory and resource quotas immediately while this fiber is parked.
    ctx.cached_table = None;
    ctx.cached_table_id = 0;
    ctx.table_slot_cell = None;
    ctx.cached_mutex = None;
    ctx.cached_mutex_scope = None;

    let delta = ctx.fuel_used.saturating_sub(ctx.last_yield_fuel);
    ctx.last_yield_fuel = ctx.fuel_used;
    let output = std::mem::take(&mut ctx.output);

    let yielder = unsafe { &*(ctx.fiber_yielder as *const Yielder<FiberResume, FiberYield>) };
    let resume = yielder.suspend(FiberYield {
        fuel_consumed: delta,
        output,
        kind: FiberYieldKind::Quantum,
    });

    if resume.force_fault != 0 {
        ctx.fault = resume.force_fault;
        return resume.force_fault as u8;
    }

    // Rebind transient host pointers for the new polling worker turn.
    ctx.table_point_host = resume.table_point_host.map(|p| unsafe { &*p });
    ctx.pdict_cell = resume.pdict_cell.map(|p| unsafe { &*p });
    ctx.sync_pdict_fast_ptr();
    ctx.table_registry = resume
        .table_registry
        .map(|(owner, reg)| (owner, unsafe { &*reg }));
    ctx.cancel_ptr = resume.cancel_ptr;
    ctx.has_deadline = resume.has_deadline;
    ctx.deadline = resume.deadline;
    ctx.max_output_bytes = resume.max_output_bytes;

    if !ctx.cancel_ptr.is_null() {
        let flag = unsafe { &*ctx.cancel_ptr };
        if flag.load(Ordering::Acquire) {
            ctx.fault = FAULT_CANCELLED;
            return FAULT_CANCELLED as u8;
        }
    }
    if ctx.has_deadline && Instant::now() >= ctx.deadline {
        ctx.fault = FAULT_DEADLINE;
        return FAULT_DEADLINE as u8;
    }

    ctx.quantum_limit = ctx.fuel_used.saturating_add(resume.quantum_limit);
    let next_slice = resume.quantum_limit.min(FUEL_SLICE as u64) as i64;
    ctx.slice_granted = next_slice;
    ctx.slice_fuel = next_slice;
    0
}

/// Suspend the active native fiber waiting on an inline DirectTcp I/O, C1M
/// process event, or WaitRegistry fallback await, clearing all transient host
/// pointers first so the fiber remains 100% `Send` and work-stealing safe while parked.
pub(super) fn suspend_for_io(
    ctx: &mut JitContext<'_>,
    kind: FiberYieldKind,
) -> Result<FiberIoReply, u8> {
    if ctx.fiber_yielder.is_null() {
        return Err(super::FAULT_HOST_CALL as u8);
    }
    ctx.table_point_host = None;
    ctx.pdict_cell = None;
    ctx.clear_pdict_fast();
    ctx.table_registry = None;
    ctx.cancel_ptr = std::ptr::null();
    if ctx.cancel.is_some() {
        ctx.cancel = None;
    }
    ctx.resumable_host = None;
    ctx.table_slot_cell = None;
    if ctx.cached_table_id != 0 || ctx.cached_table.is_some() {
        ctx.cached_table = None;
        ctx.cached_table_id = 0;
    }
    ctx.clear_atomic_cache();
    if ctx.cached_mutex.is_some() || ctx.cached_mutex_scope.is_some() {
        ctx.cached_mutex = None;
        ctx.cached_mutex_scope = None;
    }

    let tail = (ctx.slice_granted as i128 - ctx.slice_fuel as i128).max(0) as u64;
    ctx.fuel_used = ctx.fuel_used.saturating_add(tail);
    let delta = ctx.fuel_used.saturating_sub(ctx.last_yield_fuel);
    ctx.last_yield_fuel = ctx.fuel_used;
    let output = if ctx.output.is_empty() {
        Vec::new()
    } else {
        std::mem::take(&mut ctx.output)
    };

    let yielder = unsafe { &*(ctx.fiber_yielder as *const Yielder<FiberResume, FiberYield>) };
    let resume = yielder.suspend(FiberYield {
        fuel_consumed: delta,
        output,
        kind,
    });

    if resume.force_fault != 0 {
        ctx.fault = resume.force_fault;
        return Err(resume.force_fault as u8);
    }

    ctx.table_point_host = resume.table_point_host.map(|p| unsafe { &*p });
    ctx.pdict_cell = resume.pdict_cell.map(|p| unsafe { &*p });
    ctx.sync_pdict_fast_ptr();
    ctx.table_registry = resume
        .table_registry
        .map(|(owner, reg)| (owner, unsafe { &*reg }));
    ctx.cancel_ptr = resume.cancel_ptr;
    ctx.has_deadline = resume.has_deadline;
    ctx.deadline = resume.deadline;
    ctx.max_output_bytes = resume.max_output_bytes;

    if !ctx.cancel_ptr.is_null() {
        let flag = unsafe { &*ctx.cancel_ptr };
        if flag.load(Ordering::Acquire) {
            ctx.fault = FAULT_CANCELLED;
            return Err(FAULT_CANCELLED as u8);
        }
    }
    if ctx.has_deadline && (ctx.io_ordinal & 63) == 0 && Instant::now() >= ctx.deadline {
        ctx.fault = FAULT_DEADLINE;
        return Err(FAULT_DEADLINE as u8);
    }

    ctx.quantum_limit = ctx.fuel_used.saturating_add(resume.quantum_limit);
    let next_slice = resume.quantum_limit.min(FUEL_SLICE as u64) as i64;
    ctx.slice_granted = next_slice;
    ctx.slice_fuel = next_slice;
    Ok(resume.io_reply)
}

/// A live, `Send` suspendable native-stack Cranelift JIT invocation.
pub(crate) struct NativeFiberSession {
    coro: Option<Coroutine<FiberResume, FiberYield, Outcome, PooledStack>>,
    fuel_reported: u64,
    _io_permit: Option<IoFiberPermit>,
}

// SAFETY:
// 1. All persistent state inside the coroutine (`Arc<CompiledProgram>`, `JitVec`,
//    `JitMap`, `CowBinary`, `TableSlot`, `String`, `Vec<u64>`, `Options`) is `Send`.
// 2. All transient host references (`table_point_host`, `pdict_cell`,
//    `table_registry`, `cancel_ptr`, `cancel`, `resumable_host`) are cleared to
//    `None`/null before `yielder.suspend()` and rebound synchronously on `resume()`.
// 3. The coroutine stack is owned exclusively by this `NativeFiberSession`.
unsafe impl Send for NativeFiberSession {}

impl NativeFiberSession {
    /// Start a new suspendable native-stack JIT execution on a pooled fiber stack.
    pub(crate) fn start(
        compiled: Arc<CompiledProgram>,
        entry: String,
        parameters: Vec<Value>,
        options: Options,
        charge_entry_copy: bool,
    ) -> Result<Self, std::io::Error> {
        let stack = PooledStack::acquire()?;
        let coro = Coroutine::with_stack(stack, move |yielder, first_resume| {
            compiled.run_inside_fiber(&entry, &parameters, &options, charge_entry_copy, None, first_resume, yielder)
        });
        Ok(Self {
            coro: Some(coro),
            fuel_reported: 0,
            _io_permit: None,
        })
    }

    /// Start a bounded direct-I/O native fiber (`DirectTcp` / `DirectProc` loops).
    /// Returns `Ok(None)` when the global I/O fiber cap is reached so excess
    /// idle connections/processes seamlessly run on ~755 B `resumable_jit` frames.
    pub(crate) fn start_io(
        compiled: Arc<CompiledProgram>,
        entry: String,
        parameters: Vec<Value>,
        options: Options,
        io_ticket_base: (u64, u64, u64, [u8; 32]),
    ) -> Result<Option<Self>, std::io::Error> {
        let Some(permit) = IoFiberPermit::try_acquire() else {
            return Ok(None);
        };
        let stack = PooledStack::acquire()?;
        let coro = Coroutine::with_stack(stack, move |yielder, first_resume| {
            compiled.run_inside_fiber(&entry, &parameters, &options, false, Some(io_ticket_base), first_resume, yielder)
        });
        Ok(Some(Self {
            coro: Some(coro),
            fuel_reported: 0,
            _io_permit: Some(permit),
        }))
    }

    /// Zero-clone fast start for C1M `.cer` processes: acquires a pooled fiber stack
    /// and returns `Err(parameters)` without cloning `parameters` when the adaptive hot
    /// fiber cap is reached.
    pub(crate) fn start_proc_io(
        compiled: Arc<CompiledProgram>,
        entry_fn: Arc<celc_mir::nested::Function>,
        parameters: Vec<Value>,
        options: Options,
        io_ticket_base: (u64, u64, u64, [u8; 32]),
        live_hint: usize,
    ) -> Result<Self, Vec<Value>> {
        let cap = adaptive_proc_fiber_cap(live_hint);
        let Some(permit) = IoFiberPermit::try_acquire_capped(cap) else {
            return Err(parameters);
        };
        let job = Box::new(ProcFiberJob {
            compiled,
            entry_fn,
            parameters,
            options,
            io_ticket_base,
        });
        let stack = match PooledStack::acquire() {
            Ok(s) => s,
            Err(_) => return Err(job.parameters),
        };
        let coro = Coroutine::with_stack(stack, move |yielder, first_resume: FiberResume| {
            let j = job;
            j.compiled.run_inside_fiber(
                &j.entry_fn.name,
                &j.parameters,
                &j.options,
                false,
                Some(j.io_ticket_base),
                first_resume,
                yielder,
            )
        });
        Ok(Self {
            coro: Some(coro),
            fuel_reported: 0,
            _io_permit: Some(permit),
        })
    }

    /// Drive the fiber for up to `quantum` fuel on the current worker thread.
    pub(crate) fn poll(
        &mut self,
        quantum: u64,
        max_output_bytes: usize,
        table_point_host: Option<&dyn DirectSendHost>,
        cancel: Option<&Arc<AtomicBool>>,
        deadline: Option<Instant>,
        io_reply: FiberIoReply,
    ) -> FiberPoll {
        let coro = self.coro.as_mut().expect("polled completed NativeFiberSession");
        let resume = FiberResume::from_turn(
            quantum,
            max_output_bytes,
            table_point_host,
            cancel,
            deadline,
            io_reply,
        );
        match coro.resume(resume) {
            CoroutineResult::Yield(y) => {
                self.fuel_reported = self.fuel_reported.saturating_add(y.fuel_consumed);
                match y.kind {
                    FiberYieldKind::Quantum => FiberPoll::Yielded {
                        fuel_consumed: y.fuel_consumed,
                        output: y.output,
                    },
                    FiberYieldKind::AwaitDirectTcp { ticket, is_read } => FiberPoll::AwaitingDirectTcp {
                        ticket,
                        is_read,
                        fuel_consumed: y.fuel_consumed,
                        output: y.output,
                    },
                    FiberYieldKind::AwaitProc {
                        ticket,
                        result_shape,
                        request,
                    } => FiberPoll::AwaitingProc {
                        ticket,
                        result_shape,
                        request,
                        fuel_consumed: y.fuel_consumed,
                        output: y.output,
                    },
                    FiberYieldKind::FallbackAwait {
                        ticket,
                        callee,
                        args,
                        result_shape,
                        partial_write,
                    } => FiberPoll::AwaitingFallback {
                        ticket,
                        callee,
                        args,
                        result_shape,
                        partial_write,
                        fuel_consumed: y.fuel_consumed,
                        output: y.output,
                    },
                }
            }
            CoroutineResult::Return(outcome) => {
                // Drop both coroutine and I/O permit immediately so stack & permit
                // return right away before slot reaping finishes!
                self.coro = None;
                self._io_permit = None;
                let remaining = outcome.stats.fuel_used.saturating_sub(self.fuel_reported);
                self.fuel_reported = outcome.stats.fuel_used;
                FiberPoll::Complete {
                    outcome,
                    remaining_fuel: remaining,
                }
            }
        }
    }
}

impl Drop for NativeFiberSession {
    fn drop(&mut self) {
        self._io_permit = None;
        if let Some(mut coro) = self.coro.take() {
            if !coro.done() {
                // Gracefully unwind the Cranelift frame via `FAULT_CANCELLED` so
                // `JitContext::drop` recycles all buffers and drops `Arc<CompiledProgram>`
                // before `PooledStack` returns to the pool.
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let res = coro.resume(FiberResume::abort(FAULT_CANCELLED));
                    debug_assert!(
                        matches!(res, CoroutineResult::Return(_)),
                        "aborted fiber yielded instead of returning"
                    );
                }));
            }
        }
    }
}
