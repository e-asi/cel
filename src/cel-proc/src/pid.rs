//! 64-bit `Pid` (`[node:12 | gen:28 | slot:24]`), typed `TypedPid<M>`, `MonitorRef`,
//! `TimerRef`, unified single-word `Timeout` (`u64::MAX == 'infinity'`), and Erlang `ExitReason`.

use std::fmt;
use std::marker::PhantomData;
use std::num::NonZeroU64;
use std::sync::Arc;

pub const SLOT_BITS: u32 = 24;
pub const GEN_BITS: u32 = 28;
pub const NODE_BITS: u32 = 12;

pub const MAX_LOCAL_SLOTS: usize = 1 << SLOT_BITS; // 16,777,216 concurrent processes per node
pub const SLOT_MASK: u64 = (1u64 << SLOT_BITS) - 1;
pub const GEN_MASK: u32 = (1u32 << GEN_BITS) - 1;
pub const NODE_MASK: u16 = (1u16 << NODE_BITS) - 1;

/// Sentinel value encoding Erlang `'infinity'` in single-register `receive ... after` ABI.
pub const TIMEOUT_INFINITY: u64 = u64::MAX;

/// 8-byte opaque process identifier: `[node_id: 12b | generation: 28b | slot_index: 24b]`.
///
/// - `node_id == 0` names the local VM node (up to 4,095 remote peers `1..=4095`).
/// - `generation` is odd (`1, 3, ..., (1<<28)-1`) while live, giving 134,217,728 reuse
///   cycles per slot before wraparound (paired with a Worker TLS FIFO quarantine ring).
/// - `slot_index` (`1..16_777_216`) indexes the 2-level flat `ProcessTable` in O(1).
#[repr(transparent)]
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct Pid(u64);

impl Pid {
    pub const INVALID: Self = Self(0);

    #[inline(always)]
    pub const fn new(node_id: u16, generation: u32, slot_index: u32) -> Self {
        let node = (node_id & NODE_MASK) as u64;
        let gen_masked = (generation & GEN_MASK) as u64;
        let slot = (slot_index as u64) & SLOT_MASK;
        Self((node << (SLOT_BITS + GEN_BITS)) | (gen_masked << SLOT_BITS) | slot)
    }

    #[inline(always)]
    pub const fn local(generation: u32, slot_index: u32) -> Self {
        Self::new(0, generation, slot_index)
    }

    #[inline(always)]
    pub const fn from_raw(raw: u64) -> Self {
        Self(raw)
    }

    #[inline(always)]
    pub const fn raw(self) -> u64 {
        self.0
    }

    #[inline(always)]
    pub const fn is_valid(self) -> bool {
        self.0 != 0 && self.slot_index() != 0 && (self.generation() & 1) == 1
    }

    #[inline(always)]
    pub const fn is_local(self) -> bool {
        self.node_id() == 0
    }

    #[inline(always)]
    pub const fn node_id(self) -> u16 {
        ((self.0 >> (SLOT_BITS + GEN_BITS)) & (NODE_MASK as u64)) as u16
    }

    #[inline(always)]
    pub const fn generation(self) -> u32 {
        ((self.0 >> SLOT_BITS) as u32) & GEN_MASK
    }

    #[inline(always)]
    pub const fn slot_index(self) -> u32 {
        (self.0 & SLOT_MASK) as u32
    }
}

impl fmt::Debug for Pid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "<Pid {}.{}.{}>",
            self.node_id(),
            self.slot_index(),
            self.generation()
        )
    }
}

impl fmt::Display for Pid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "<{}.{}.{}>",
            self.node_id(),
            self.slot_index(),
            self.generation()
        )
    }
}

/// Statically typed process handle `Pid<M>` that erases at zero cost to `Pid`.
#[repr(transparent)]
pub struct TypedPid<M> {
    pid: Pid,
    _marker: PhantomData<fn(M)>,
}

impl<M> Copy for TypedPid<M> {}
impl<M> Clone for TypedPid<M> {
    #[inline(always)]
    fn clone(&self) -> Self {
        *self
    }
}
impl<M> PartialEq for TypedPid<M> {
    #[inline(always)]
    fn eq(&self, other: &Self) -> bool {
        self.pid == other.pid
    }
}
impl<M> Eq for TypedPid<M> {}
impl<M> std::hash::Hash for TypedPid<M> {
    #[inline(always)]
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.pid.hash(state);
    }
}
impl<M> fmt::Debug for TypedPid<M> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.pid.fmt(f)
    }
}

impl<M> TypedPid<M> {
    #[inline(always)]
    pub const fn from_untyped(pid: Pid) -> Self {
        Self {
            pid,
            _marker: PhantomData,
        }
    }

    #[inline(always)]
    pub const fn as_any(self) -> Pid {
        self.pid
    }

    #[inline(always)]
    pub const fn raw(self) -> u64 {
        self.pid.raw()
    }
}

/// Unique unidirectional monitor reference (`process:monitor(pid) -> MonitorRef`).
#[repr(transparent)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct MonitorRef(pub NonZeroU64);

impl MonitorRef {
    #[inline(always)]
    pub const fn raw(self) -> u64 {
        self.0.get()
    }

    #[inline(always)]
    pub fn from_raw(raw: u64) -> Option<Self> {
        NonZeroU64::new(raw).map(Self)
    }
}

/// O(1) shard-routed business timer reference (`[worker: 12b | gen_low20: 20b | slot: 32b]`).
#[repr(transparent)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TimerRef(pub NonZeroU64);

impl TimerRef {
    #[inline(always)]
    pub fn encode(worker: u16, wheel_gen: u32, wheel_slot: u32) -> Self {
        let w = ((worker & 0x0FFF) as u64) << 52;
        // Ensure non-zero even if low 20 bits of generation & slot_index happen to be 0:
        // wheel generations start at 1 and wrap to 1, and low 20 bits are forced odd/non-zero via `max(1)` when needed.
        let g = ((wheel_gen & 0x000F_FFFF) as u64) << 32;
        let raw = w | g | (wheel_slot as u64);
        Self(NonZeroU64::new(if raw == 0 { 1u64 << 32 } else { raw }).unwrap())
    }

    #[inline(always)]
    pub const fn worker(self) -> usize {
        ((self.0.get() >> 52) & 0x0FFF) as usize
    }

    #[inline(always)]
    pub const fn gen_low20(self) -> u32 {
        ((self.0.get() >> 32) & 0x000F_FFFF) as u32
    }

    #[inline(always)]
    pub const fn wheel_slot(self) -> u32 {
        self.0.get() as u32
    }

    #[inline(always)]
    pub const fn raw(self) -> u64 {
        self.0.get()
    }

    #[inline(always)]
    pub fn from_raw(raw: u64) -> Option<Self> {
        NonZeroU64::new(raw).map(Self)
    }
}

/// Single-word encoded `receive ... after` timeout (`'infinity'` == `u64::MAX`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Timeout {
    Ms(u64),
    Infinity,
}

impl Timeout {
    #[inline(always)]
    pub const fn to_raw_u64(self) -> u64 {
        match self {
            Self::Ms(ms) if ms < TIMEOUT_INFINITY => ms,
            Self::Ms(_) | Self::Infinity => TIMEOUT_INFINITY,
        }
    }

    #[inline(always)]
    pub const fn from_raw_u64(raw: u64) -> Self {
        if raw == TIMEOUT_INFINITY {
            Self::Infinity
        } else {
            Self::Ms(raw)
        }
    }

    #[inline(always)]
    pub const fn is_infinity(self) -> bool {
        matches!(self, Self::Infinity)
    }

    #[inline(always)]
    pub const fn is_zero(self) -> bool {
        matches!(self, Self::Ms(0))
    }
}

/// Erlang/OTP process termination & exit signal reason.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExitReason {
    /// `'normal'` — silently ignored by non-trapping linked peers.
    Normal,
    /// `'kill'` — untrappable incoming signal; **always downgrades to `Killed` on broadcast**.
    Kill,
    /// `'killed'` — trappable signal broadcast when a process is terminated by `'kill'`.
    Killed,
    /// `'shutdown'` — standard OTP supervisor shutdown signal.
    Shutdown,
    /// `{'shutdown', term}` — parameterized OTP supervisor shutdown signal.
    ShutdownWith(u64),
    /// `'noproc'` — emitted in `DOWN` when monitoring a non-existent or already-dead `Pid`.
    Noproc,
    /// `'mailbox_overflow'` — emitted when `max_mailbox_len > 0` hard limit is exceeded.
    MailboxOverflow,
    /// Interned Cel `atom` ID.
    Atom(u32),
    /// Arbitrary diagnostic string / panic reason.
    Custom(Arc<str>),
}

impl ExitReason {
    #[inline(always)]
    pub fn is_normal(&self) -> bool {
        matches!(self, Self::Normal)
    }

    #[inline(always)]
    pub fn is_untrappable_kill(&self) -> bool {
        matches!(self, Self::Kill)
    }

    #[inline(always)]
    pub fn is_supervisor_shutdown(&self) -> bool {
        matches!(self, Self::Shutdown | Self::ShutdownWith(_))
    }

    /// Reason propagated to `links` and `monitors_in`: `'kill'` strictly downgrades to `'killed'`.
    #[inline(always)]
    pub fn broadcast_reason(&self) -> Self {
        match self {
            Self::Kill => Self::Killed,
            other => other.clone(),
        }
    }
}
