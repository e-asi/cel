//! C1M Erlang-on-Cel Process Actor Runtime (`cel-proc`).
//!
//! Core guarantees:
//! - **320-byte cache-isolated `ProcessSlot` (PCB)** with embedded Vyukov `mailbox_stub` (0 heap
//!   nodes when idle), 128-byte (16-slot) inline Stackless frame, 4-state `call_epoch` same-line
//!   fast sync-reply slot, and 2-slot `recv_marks` ring with node-removal fixup.
//! - **64-byte `#[repr(C, align(8))] Envelope`** supporting zero-heap inline `Copy` (`<= 40B`) and
//!   zero-heap inline managed values (`<= 32B` with in-place destructor).
//! - **64-bit `Pid` (`[node:12 | gen:28 | slot:24]`)** over a 2-level lazy flat `ProcessTable`
//!   paired with a 256-slot per-worker FIFO free-slot quarantine ring (`> 1.34e8` ABA reuse cycles).
//! - **Per-Worker Dual `HierarchicalWheel`s**: `recv_wheel` (32B/node, thread-local lock-free +
//!   `reschedule_in_place` + lock-free `remote_cancels`) and `biz_wheel` (96B/node, O(1) cross-core
//!   `cancel_timer`), honoring the `'infinity'` / `0` / `ms` 3-tier `receive ... after` contract.
//! - **Decentralized Erlang 4-Signal Engine**: `ProcessCold` 2-slot ordered spinlocks, `'kill'` ->
//!   `'killed'` downgrade, OTP parent `'shutdown'` `gen_server` intercept, `owned_resources`
//!   deterministic cleanup, and chunked multi-core broadcast (`> 16` fanout).

pub mod envelope;
pub mod gen_server;
pub mod pcb;
pub mod pid;
pub mod runtime;
pub mod table;

pub use envelope::{type_tag_of, Envelope, EnvelopeKind};
pub use gen_server::{
    CallError, CallResult, CastResult, From, FromAny, GenServer, Info, Init, NextAction,
};
pub use pcb::{
    FrameSlotDropFn, JitResumeFn, MsgHeader, MsgNode, OwnedResource, ProcessCold, ProcessSlot,
    RecvMark, ScanOutcome, StaticDropMap, StepOutcome, FLAG_GEN_SERVER,
};
pub use pid::{
    ExitReason, MonitorRef, Pid, Timeout, TimerRef, TypedPid, MAX_LOCAL_SLOTS, TIMEOUT_INFINITY,
};
pub use runtime::{approx_now, 
    set_last_step_outcome, BizTimer, CallPoll, ProcConfig, ProcContext, ProcError, ProcHandle,
    ProcRuntime, ProcessInfo, ReceivePoll, RecvWait, CONTEXT_REDS,
};
pub use table::{AtomPidTable, ProcessGroups, ProcessTable, MAX_PAGES, PAGE_SLOTS};
