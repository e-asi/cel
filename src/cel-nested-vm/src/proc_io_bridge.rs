//! Sharded `DirectPoller` I/O bridge (`ProcIoBridge`) for the C1M `cel-proc` runtime (RFC v2.1 Phase 4.1).
//!
//! - Mounts `cel_net::sockets::DirectPoller` as `cel_scheduler::IdlePollHook` on `ProcRuntime`
//!   so worker threads harvest ready `EPOLLIN` / `EPOLLOUT` sockets inline with zero dedicated
//!   reactor threads and zero Tokio tasks.
//! - Stores `DirectTcp` and `DirectListener` handles in a 2-level wait-free `ArcSwapOption` table
//!   indexed directly by 20-bit per-shard handle slots (`16,777,200` wait-free slots across 16 shards).
//! - Supports 100% stackless zero-fiber passive TCP (`JitWaitKind::IoWait`) and zero-copy active TCP
//!   (`{'tcp', sock, SharedBytes}`, `{'tcp_closed', sock}`, `{'tcp_error', sock, reason}`,
//!   `{'tcp_passive', sock}`).
//! - Registers every owned socket/listener in `ProcessCold.owned_resources` (`attach_owned_resource`)
//!   so crashing or `'kill'`ed processes deterministically close their OS file descriptors with
//!   zero fd leaks.

use std::collections::HashMap;
use std::io;
use std::mem::MaybeUninit;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock, Weak};

use arc_swap::ArcSwapOption;
use cel_net::sockets::{
    self, DirectAcceptArm, DirectConnectArm, DirectConnectResume, DirectListener, DirectModeReadArm,
    DirectPollEvent, DirectPoller, DirectReadActiveOutcome, DirectReadArmWith, DirectReadHook,
    DirectReadMode, DirectReadTicket, DirectTcp, DirectWriteArm, HandleAllocator, SocketSlots,
};
use cel_proc::{Envelope, EnvelopeKind, ExitReason, Pid, ProcHandle};
use celc_mir::atom::AtomId;
use celc_mir::sum_layout::SharedBytes;

use crate::cranelift_jit::proc_stackless::UnboxedProcMsg;

const BASE_TAG_MASK: u32 = 0x3FFF_FFFF;
const UNBOXED_TAG_BIT: u32 = 0x4000_0000;

const SOCKET_PAGE_SHIFT: usize = 12;
const SOCKET_PAGE_SIZE: usize = 1 << SOCKET_PAGE_SHIFT; // 4,096
const SOCKET_PAGE_MASK: usize = SOCKET_PAGE_SIZE - 1;
const SOCKET_PAGE_COUNT: usize = 256; // 256 * 4,096 = 1,048,576 slots per shard

#[repr(C)]
#[derive(Clone, Copy)]
struct InlineTuple2([u64; 5]);

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct TcpSchemaTags {
    /// `{atom, u64, Binary}` -> `{'tcp', sock, data}`
    pub data_tag32: u32,
    /// `{atom, u64, String}` -> `{'tcp_error', sock, reason}`
    pub error_tag32: u32,
    /// `{atom, u64}` -> `{'tcp_closed', sock}` / `{'tcp_passive', sock}`
    pub status_tag32: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ActiveCreditMode {
    Once,
    Continuous,
    Count(u16),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ActivePacketKind {
    Raw,
    Line,
    Packet2,
    Packet4,
}

impl ActivePacketKind {
    fn from_code(code: u64) -> Option<Self> {
        match code {
            0 => Some(Self::Raw),
            1 => Some(Self::Line),
            2 => Some(Self::Packet2),
            4 => Some(Self::Packet4),
            _ => None,
        }
    }
}

pub(crate) struct ActiveTcpConfig {
    pub credit: ActiveCreditMode,
    pub packet: ActivePacketKind,
    pub max_bytes: usize,
    pub buf: Vec<u8>,
}

pub(crate) struct ProcTcpEntry {
    pub handle: u64,
    pub direct: Arc<DirectTcp>,
    pub owner_pid: AtomicU64,
    pub is_active: AtomicBool,
    pub pumping: AtomicBool,
    pub repump: AtomicBool,
    pub active: Mutex<Option<ActiveTcpConfig>>,
}

pub(crate) struct ProcListenerEntry {
    pub handle: u64,
    pub listener: Arc<DirectListener>,
    pub owner_pid: AtomicU64,
}

type StreamPage = Box<[ArcSwapOption<ProcTcpEntry>]>;
type ListenerPage = Box<[ArcSwapOption<ProcListenerEntry>]>;

struct ProcSocketShard {
    allocator: Arc<HandleAllocator>,
    pages: Box<[OnceLock<StreamPage>]>,
    overflow: RwLock<HashMap<u64, Arc<ProcTcpEntry>>>,
    listener_pages: Box<[OnceLock<ListenerPage>]>,
    listener_overflow: RwLock<HashMap<u64, Arc<ProcListenerEntry>>>,
}

impl ProcSocketShard {
    fn new(shard_idx: u8) -> Self {
        let mut pages = Vec::with_capacity(SOCKET_PAGE_COUNT);
        let mut listener_pages = Vec::with_capacity(SOCKET_PAGE_COUNT);
        for _ in 0..SOCKET_PAGE_COUNT {
            pages.push(OnceLock::new());
            listener_pages.push(OnceLock::new());
        }
        Self {
            allocator: HandleAllocator::new(shard_idx),
            pages: pages.into_boxed_slice(),
            overflow: RwLock::new(HashMap::new()),
            listener_pages: listener_pages.into_boxed_slice(),
            listener_overflow: RwLock::new(HashMap::new()),
        }
    }

    fn alloc_stream_page() -> StreamPage {
        let mut v = Vec::with_capacity(SOCKET_PAGE_SIZE);
        for _ in 0..SOCKET_PAGE_SIZE {
            v.push(ArcSwapOption::empty());
        }
        v.into_boxed_slice()
    }

    fn alloc_listener_page() -> ListenerPage {
        let mut v = Vec::with_capacity(SOCKET_PAGE_SIZE);
        for _ in 0..SOCKET_PAGE_SIZE {
            v.push(ArcSwapOption::empty());
        }
        v.into_boxed_slice()
    }
}

pub(crate) struct ProcIoBridge {
    proc_handle: ProcHandle,
    poller: Arc<DirectPoller>,
    slots: SocketSlots,
    shards: Box<[ProcSocketShard]>,
    shard_mask: usize,
    next_shard: AtomicUsize,
    listener_count: AtomicUsize,
    tags: TcpSchemaTags,
    atom_tcp: u64,
    atom_tcp_closed: u64,
    atom_tcp_error: u64,
    atom_tcp_passive: u64,
}

static ACTIVE_BRIDGES: OnceLock<RwLock<Vec<Weak<ProcIoBridge>>>> = OnceLock::new();

fn active_bridges() -> &'static RwLock<Vec<Weak<ProcIoBridge>>> {
    ACTIVE_BRIDGES.get_or_init(|| RwLock::new(Vec::new()))
}

pub(crate) fn on_proc_socket_owner_exit(handle: u64, owner: Pid, _reason: &ExitReason) {
    let bridges: Vec<Arc<ProcIoBridge>> = {
        let guard = active_bridges().read().unwrap_or_else(|e| e.into_inner());
        guard.iter().filter_map(Weak::upgrade).collect()
    };
    for bridge in bridges {
        if bridge.close_if_owned_by(handle, owner) {
            break;
        }
    }
}

struct PassiveWakeHook {
    proc_handle: ProcHandle,
    pid: Pid,
}

impl DirectReadHook for PassiveWakeHook {
    #[inline]
    fn on_direct_read(&self, _ticket: DirectReadTicket, _timed_out: bool, _readable: bool) {
        let _ = self.proc_handle.notify_io_ready(self.pid);
    }

    #[inline]
    fn on_direct_write(&self, _ticket: DirectReadTicket, _timed_out: bool, _writable: bool) {
        let _ = self.proc_handle.notify_io_ready(self.pid);
    }
}

struct ActivePumpHook {
    bridge: Weak<ProcIoBridge>,
    handle: u64,
}

impl DirectReadHook for ActivePumpHook {
    #[inline]
    fn on_direct_read(&self, _ticket: DirectReadTicket, _timed_out: bool, _readable: bool) {
        if let Some(bridge) = self.bridge.upgrade() {
            if let Some(entry) = bridge.get_stream(self.handle) {
                bridge.pump_active_entry(&entry);
            }
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) enum PacketReadKind {
    Line,
    Packet2,
    Packet4,
    Until(Vec<u8>),
}

impl PacketReadKind {
    pub(crate) fn from_code(code: u64, delim: &[u8]) -> Result<Self, String> {
        match code {
            1 => Ok(Self::Line),
            2 => Ok(Self::Packet2),
            4 => Ok(Self::Packet4),
            8 => {
                if delim.is_empty() || delim.len() > 8 {
                    Err("read delimiter must be 1..8 bytes".into())
                } else {
                    Ok(Self::Until(delim.to_vec()))
                }
            }
            _ => Err("invalid packet framing mode".into()),
        }
    }
}

pub(crate) enum PendingIoOp {
    Connect {
        handle: u64,
        direct: Arc<DirectTcp>,
    },
    Accept {
        listener: Arc<DirectListener>,
    },
    Read {
        direct: Arc<DirectTcp>,
        max_bytes: usize,
    },
    ReadExact {
        direct: Arc<DirectTcp>,
        target_bytes: usize,
        buf: Vec<u8>,
    },
    ReadPacket {
        direct: Arc<DirectTcp>,
        kind: PacketReadKind,
        max_bytes: usize,
        buf: Vec<u8>,
        frame_hdr: [u8; 4],
        hdr_used: u8,
        body_len: Option<usize>,
    },
    Write {
        direct: Arc<DirectTcp>,
        bytes: SharedBytes,
        written: usize,
        reported_len: u64,
    },
}

impl PendingIoOp {
    #[inline]
    pub(crate) fn abort(&self) {
        match self {
            Self::Connect { direct, .. } => {
                direct.close_now();
            }
            Self::Accept { listener } => {
                listener.cancel_direct_acceptor();
            }
            Self::Read { direct, .. } => {
                direct.cancel_direct_reader();
            }
            Self::ReadExact { direct, buf, .. } => {
                direct.cancel_direct_reader();
                if !buf.is_empty() {
                    direct.close_now();
                }
            }
            Self::ReadPacket {
                direct,
                buf,
                hdr_used,
                body_len,
                ..
            } => {
                direct.cancel_direct_reader();
                if !buf.is_empty() || *hdr_used != 0 || body_len.is_some() {
                    direct.close_now();
                }
            }
            Self::Write {
                direct, written, ..
            } => {
                direct.cancel_direct_writer();
                if *written > 0 {
                    direct.close_now();
                }
            }
        }
    }
}

pub(crate) enum IoPollOutcome {
    ReadyU64(Result<u64, String>),
    ReadyBytes(Result<SharedBytes, String>),
    ReadyOptBytes(Result<Option<SharedBytes>, String>),
    Armed(PendingIoOp),
    YieldMore(PendingIoOp),
}

impl ProcIoBridge {
    pub(crate) fn start(
        proc_handle: ProcHandle,
        workers: usize,
        tags: TcpSchemaTags,
    ) -> Result<Arc<Self>, String> {
        let shard_count = if workers <= 1 {
            1
        } else {
            workers.next_power_of_two().clamp(2, 16)
        };
        let poller = Arc::new(
            DirectPoller::with_shards(shard_count).map_err(|e| format!("DirectPoller init: {e}"))?,
        );
        let mut shards = Vec::with_capacity(shard_count);
        for idx in 0..shard_count {
            shards.push(ProcSocketShard::new(idx as u8));
        }
        let bridge = Arc::new(Self {
            proc_handle: proc_handle.clone(),
            poller,
            slots: SocketSlots::unbounded(),
            shards: shards.into_boxed_slice(),
            shard_mask: shard_count - 1,
            next_shard: AtomicUsize::new(0),
            listener_count: AtomicUsize::new(0),
            tags,
            atom_tcp: AtomId::from("tcp").raw(),
            atom_tcp_closed: AtomId::from("tcp_closed").raw(),
            atom_tcp_error: AtomId::from("tcp_error").raw(),
            atom_tcp_passive: AtomId::from("tcp_passive").raw(),
        });
        {
            let mut guard = active_bridges().write().unwrap_or_else(|e| e.into_inner());
            guard.retain(|w| w.strong_count() > 0);
            guard.push(Arc::downgrade(&bridge));
        }
        proc_handle.attach_io_hook(Arc::downgrade(&bridge) as Weak<dyn cel_scheduler::IdlePollHook>);
        Ok(bridge)
    }

    pub(crate) fn shutdown_all(&self) {
        for shard in self.shards.iter() {
            for page_cell in shard.pages.iter() {
                if let Some(page) = page_cell.get() {
                    for cell in page.iter() {
                        if let Some(entry) = cell.swap(None) {
                            entry.is_active.store(false, Ordering::Release);
                            entry.direct.close_now();
                            shard.allocator.release(entry.handle);
                        }
                    }
                }
            }
            {
                let mut ov = shard.overflow.write().unwrap_or_else(|e| e.into_inner());
                for (_, entry) in ov.drain() {
                    entry.is_active.store(false, Ordering::Release);
                    entry.direct.close_now();
                    shard.allocator.release(entry.handle);
                }
            }
            for page_cell in shard.listener_pages.iter() {
                if let Some(page) = page_cell.get() {
                    for cell in page.iter() {
                        if let Some(entry) = cell.swap(None) {
                            entry.listener.close_now();
                            shard.allocator.release(entry.handle);
                        }
                    }
                }
            }
            {
                let mut ov = shard
                    .listener_overflow
                    .write()
                    .unwrap_or_else(|e| e.into_inner());
                for (_, entry) in ov.drain() {
                    entry.listener.close_now();
                    shard.allocator.release(entry.handle);
                }
            }
        }
        self.listener_count.store(0, Ordering::Release);
        let mut guard = active_bridges().write().unwrap_or_else(|e| e.into_inner());
        guard.retain(|w| w.strong_count() > 0 && !std::ptr::eq(w.as_ptr(), self as *const Self));
    }

    #[inline]
    fn alloc_handle_on_shard(&self, shard_idx: usize) -> u64 {
        self.shards[shard_idx & self.shard_mask].allocator.alloc()
    }

    #[inline]
    fn release_handle(&self, handle: u64) {
        if let Some(shard) = self.shards.get((handle as usize) & self.shard_mask) {
            shard.allocator.release(handle);
        }
    }

    fn insert_stream(&self, entry: Arc<ProcTcpEntry>) {
        let handle = entry.handle;
        let shard = &self.shards[(handle as usize) & self.shard_mask];
        let slot = ((handle >> 4) & 0xF_FFFF) as usize;
        if slot < sockets::DIRECT_SLOT_OVERFLOW {
            let page = shard.pages[slot >> SOCKET_PAGE_SHIFT]
                .get_or_init(ProcSocketShard::alloc_stream_page);
            page[slot & SOCKET_PAGE_MASK].store(Some(entry));
        } else {
            shard
                .overflow
                .write()
                .unwrap_or_else(|e| e.into_inner())
                .insert(handle, entry);
        }
    }

    #[inline]
    pub(crate) fn get_stream(&self, handle: u64) -> Option<Arc<ProcTcpEntry>> {
        let shard = self.shards.get((handle as usize) & self.shard_mask)?;
        let slot = ((handle >> 4) & 0xF_FFFF) as usize;
        if slot < sockets::DIRECT_SLOT_OVERFLOW {
            let page = shard.pages[slot >> SOCKET_PAGE_SHIFT].get()?;
            let guard = page[slot & SOCKET_PAGE_MASK].load();
            let entry = guard.as_ref()?;
            if entry.handle == handle {
                return Some(Arc::clone(entry));
            }
            return None;
        }
        shard
            .overflow
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(&handle)
            .cloned()
    }

    fn take_stream(&self, handle: u64) -> Option<Arc<ProcTcpEntry>> {
        let shard = self.shards.get((handle as usize) & self.shard_mask)?;
        let slot = ((handle >> 4) & 0xF_FFFF) as usize;
        if slot < sockets::DIRECT_SLOT_OVERFLOW {
            let page = shard.pages[slot >> SOCKET_PAGE_SHIFT].get()?;
            let cell = &page[slot & SOCKET_PAGE_MASK];
            loop {
                let cur = cell.load();
                let entry = cur.as_ref()?;
                if entry.handle != handle {
                    return None;
                }
                let prev = cell.compare_and_swap(&cur, None);
                if prev.as_ref().is_some_and(|p| Arc::ptr_eq(p, entry)) {
                    return Some(Arc::clone(entry));
                }
            }
        }
        shard
            .overflow
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&handle)
    }

    fn insert_listener(&self, entry: Arc<ProcListenerEntry>) {
        let handle = entry.handle;
        let shard = &self.shards[(handle as usize) & self.shard_mask];
        let slot = ((handle >> 4) & 0xF_FFFF) as usize;
        let replaced = if slot < sockets::DIRECT_SLOT_OVERFLOW {
            let page = shard.listener_pages[slot >> SOCKET_PAGE_SHIFT]
                .get_or_init(ProcSocketShard::alloc_listener_page);
            page[slot & SOCKET_PAGE_MASK].swap(Some(entry)).is_some()
        } else {
            shard
                .listener_overflow
                .write()
                .unwrap_or_else(|e| e.into_inner())
                .insert(handle, entry)
                .is_some()
        };
        if !replaced {
            self.listener_count.fetch_add(1, Ordering::Release);
        }
    }

    #[inline]
    pub(crate) fn get_listener(&self, handle: u64) -> Option<Arc<ProcListenerEntry>> {
        if self.listener_count.load(Ordering::Acquire) == 0 {
            return None;
        }
        let shard = self.shards.get((handle as usize) & self.shard_mask)?;
        let slot = ((handle >> 4) & 0xF_FFFF) as usize;
        if slot < sockets::DIRECT_SLOT_OVERFLOW {
            let page = shard.listener_pages[slot >> SOCKET_PAGE_SHIFT].get()?;
            let guard = page[slot & SOCKET_PAGE_MASK].load();
            let entry = guard.as_ref()?;
            if entry.handle == handle {
                return Some(Arc::clone(entry));
            }
            return None;
        }
        shard
            .listener_overflow
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(&handle)
            .cloned()
    }

    fn take_listener(&self, handle: u64) -> Option<Arc<ProcListenerEntry>> {
        if self.listener_count.load(Ordering::Acquire) == 0 {
            return None;
        }
        let shard = self.shards.get((handle as usize) & self.shard_mask)?;
        let slot = ((handle >> 4) & 0xF_FFFF) as usize;
        let out = if slot < sockets::DIRECT_SLOT_OVERFLOW {
            let page = shard.listener_pages[slot >> SOCKET_PAGE_SHIFT].get()?;
            let cell = &page[slot & SOCKET_PAGE_MASK];
            loop {
                let cur = cell.load();
                let entry = cur.as_ref()?;
                if entry.handle != handle {
                    break None;
                }
                let prev = cell.compare_and_swap(&cur, None);
                if prev.as_ref().is_some_and(|p| Arc::ptr_eq(p, entry)) {
                    break Some(Arc::clone(entry));
                }
            }
        } else {
            shard
                .listener_overflow
                .write()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&handle)
        };
        if out.is_some() {
            self.listener_count.fetch_sub(1, Ordering::AcqRel);
        }
        out
    }

    fn close_if_owned_by(&self, handle: u64, owner: Pid) -> bool {
        let owner_raw = owner.raw();
        if let Some(entry) = self.get_stream(handle) {
            if entry.owner_pid.load(Ordering::Acquire) == owner_raw {
                if let Some(taken) = self.take_stream(handle) {
                    taken.is_active.store(false, Ordering::Release);
                    taken.direct.close_now();
                    self.release_handle(handle);
                }
                return true;
            }
        }
        if let Some(entry) = self.get_listener(handle) {
            if entry.owner_pid.load(Ordering::Acquire) == owner_raw {
                if let Some(taken) = self.take_listener(handle) {
                    taken.listener.close_now();
                    self.release_handle(handle);
                }
                return true;
            }
        }
        false
    }

    // -----------------------------------------------------------------------
    // Synchronous Non-Suspending TCP Operations
    // -----------------------------------------------------------------------

    pub(crate) fn listen(&self, owner: Pid, addr_str: &str) -> Result<u64, String> {
        let addr: SocketAddr = addr_str
            .parse()
            .map_err(|e| format!("invalid socket address `{addr_str}`: {e}"))?;
        let slot_guard = self.slots.acquire().map_err(|e| e.to_string())?;
        let shard_idx = self.next_shard.fetch_add(1, Ordering::Relaxed) & self.shard_mask;
        let handle = self.alloc_handle_on_shard(shard_idx);
        let listener = match DirectListener::bind_direct(
            addr,
            handle,
            self.slots.clone(),
            Arc::clone(&self.poller),
        ) {
            Ok(l) => l,
            Err(e) => {
                drop(slot_guard);
                self.release_handle(handle);
                return Err(e.to_string());
            }
        };
        drop(slot_guard);
        let entry = Arc::new(ProcListenerEntry {
            handle,
            listener,
            owner_pid: AtomicU64::new(owner.raw()),
        });
        self.insert_listener(entry);
        if !self
            .proc_handle
            .attach_owned_resource(owner, handle, on_proc_socket_owner_exit)
        {
            return Err("owning process already exiting".into());
        }
        Ok(handle)
    }

    pub(crate) fn close(&self, _caller: Pid, handle: u64) -> Result<bool, String> {
        if let Some(entry) = self.take_stream(handle) {
            entry.is_active.store(false, Ordering::Release);
            let prev_owner = entry.owner_pid.load(Ordering::Acquire);
            let closed = entry.direct.close_now();
            if prev_owner != 0 {
                let _ = self
                    .proc_handle
                    .detach_owned_resource(Pid::from_raw(prev_owner), handle);
            }
            self.release_handle(handle);
            return Ok(closed);
        }
        if let Some(entry) = self.take_listener(handle) {
            let prev_owner = entry.owner_pid.load(Ordering::Acquire);
            let closed = entry.listener.close_now();
            if prev_owner != 0 {
                let _ = self
                    .proc_handle
                    .detach_owned_resource(Pid::from_raw(prev_owner), handle);
            }
            self.release_handle(handle);
            return Ok(closed);
        }
        Ok(false)
    }

    pub(crate) fn local_addr(&self, handle: u64) -> Result<String, String> {
        if let Some(entry) = self.get_stream(handle) {
            return entry
                .direct
                .local_addr_direct()
                .map(|a| a.to_string())
                .map_err(|e| e.to_string());
        }
        if let Some(entry) = self.get_listener(handle) {
            return entry
                .listener
                .local_addr_direct()
                .map(|a| a.to_string())
                .map_err(|e| e.to_string());
        }
        Err("unknown or closed socket handle".into())
    }

    pub(crate) fn peer_addr(&self, handle: u64) -> Result<String, String> {
        if let Some(entry) = self.get_stream(handle) {
            return entry
                .direct
                .peer_addr_direct()
                .map(|a| a.to_string())
                .map_err(|e| e.to_string());
        }
        if self.get_listener(handle).is_some() {
            return Err("listener has no peer address".into());
        }
        Err("unknown or closed socket handle".into())
    }

    pub(crate) fn nodelay(&self, handle: u64) -> Result<bool, String> {
        if let Some(entry) = self.get_stream(handle) {
            return entry.direct.nodelay_direct().map_err(|e| e.to_string());
        }
        Err("unknown or closed socket handle".into())
    }

    pub(crate) fn set_nodelay(&self, handle: u64, enabled: bool) -> Result<bool, String> {
        if let Some(entry) = self.get_stream(handle) {
            entry
                .direct
                .set_nodelay_direct(enabled)
                .map_err(|e| e.to_string())?;
            return Ok(true);
        }
        Err("unknown or closed socket handle".into())
    }

    pub(crate) fn controlling_process(
        self: &Arc<Self>,
        caller: Pid,
        handle: u64,
        new_owner: Pid,
    ) -> Result<bool, String> {
        if new_owner == Pid::INVALID {
            return Err("invalid target Pid".into());
        }
        let Some(entry) = self.get_stream(handle) else {
            return Err("unknown or closed socket handle".into());
        };
        let caller_raw = caller.raw();
        let new_raw = new_owner.raw();
        if entry.owner_pid.load(Ordering::Acquire) != caller_raw {
            return Err("not current socket controller".into());
        }
        if caller_raw == new_raw {
            return Ok(true);
        }
        if entry
            .owner_pid
            .compare_exchange(caller_raw, new_raw, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Err("not current socket controller".into());
        }
        entry.direct.set_owner(new_raw);
        entry.direct.clear_hook();

        if !self
            .proc_handle
            .attach_owned_resource(new_owner, handle, on_proc_socket_owner_exit)
        {
            let _ = self.proc_handle.detach_owned_resource(caller, handle);
            return Err("target controlling process is not alive".into());
        }
        let _ = self.proc_handle.detach_owned_resource(caller, handle);

        if entry.is_active.load(Ordering::Acquire) {
            self.pump_active_entry(&entry);
            self.proc_handle
                .wake_idle_for_io((handle as usize) & self.shard_mask);
        }
        Ok(true)
    }

    pub(crate) fn set_active(
        self: &Arc<Self>,
        caller: Pid,
        handle: u64,
        mode: u64,
        count: u64,
        packet_code: u64,
        max_bytes: u64,
    ) -> Result<bool, String> {
        let packet = ActivePacketKind::from_code(packet_code)
            .ok_or_else(|| "invalid socket arguments or byte limits".to_owned())?;
        if mode != 0 && (max_bytes == 0 || max_bytes > (sockets::MAX_BYTES as u64)) {
            return Err("invalid socket arguments or byte limits".into());
        }
        let credit = match mode {
            0 => None,
            1 => Some(ActiveCreditMode::Once),
            2 => Some(ActiveCreditMode::Continuous),
            3 => {
                if !(1..=32_767).contains(&count) {
                    return Err("invalid socket arguments or byte limits".into());
                }
                Some(ActiveCreditMode::Count(count as u16))
            }
            _ => return Err("invalid socket arguments or byte limits".into()),
        };

        let Some(entry) = self.get_stream(handle) else {
            return Err("unknown or closed socket handle".into());
        };
        if entry.owner_pid.load(Ordering::Acquire) != caller.raw() {
            return Err("not current socket controller".into());
        }
        if entry.direct.is_closed() {
            return Err("socket closed".into());
        }

        match credit {
            None => {
                entry.is_active.store(false, Ordering::Release);
                entry.direct.cancel_direct_reader();
                entry.direct.clear_hook();
                let mut guard = entry.active.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(prev) = guard.take() {
                    if !prev.buf.is_empty() {
                        entry.direct.stash_unread(&prev.buf);
                    }
                }
                Ok(true)
            }
            Some(credit_mode) => {
                entry.direct.cancel_direct_reader();
                entry.direct.clear_hook();
                {
                    let mut guard = entry.active.lock().unwrap_or_else(|e| e.into_inner());
                    let carry = guard.take().map(|p| p.buf).unwrap_or_default();
                    *guard = Some(ActiveTcpConfig {
                        credit: credit_mode,
                        packet,
                        max_bytes: max_bytes as usize,
                        buf: carry,
                    });
                    entry.is_active.store(true, Ordering::Release);
                }
                self.pump_active_entry(&entry);
                self.proc_handle
                    .wake_idle_for_io((handle as usize) & self.shard_mask);
                Ok(true)
            }
        }
    }

    // -----------------------------------------------------------------------
    // Active Mode Non-Blocking Pump & Zero-Copy Mailbox Delivery
    // -----------------------------------------------------------------------

    #[inline]
    fn send_tcp_data(&self, owner: Pid, sock: u64, bytes: SharedBytes) -> bool {
        let extra_kib = (bytes.len() / 1024) as u32;
        let fast_tag = (self.tags.data_tag32 & BASE_TAG_MASK).max(1) | UNBOXED_TAG_BIT;
        let msg = UnboxedProcMsg::from_tcp_data(self.atom_tcp, sock, bytes);
        let env = Envelope::with_custom_tag(EnvelopeKind::UserInfo, 0, fast_tag, 0, 0, msg);
        self.proc_handle
            .send_envelope_with_kib(owner, extra_kib, env)
    }

    #[inline]
    fn send_tcp_error(&self, owner: Pid, sock: u64, reason: String) -> bool {
        let fast_tag = (self.tags.error_tag32 & BASE_TAG_MASK).max(1) | UNBOXED_TAG_BIT;
        let msg = UnboxedProcMsg::from_tcp_error(self.atom_tcp_error, sock, reason);
        let env = Envelope::with_custom_tag(EnvelopeKind::UserInfo, 0, fast_tag, 0, 0, msg);
        self.proc_handle.send_envelope_with_kib(owner, 0, env)
    }

    #[inline]
    fn send_tcp_status(&self, owner: Pid, atom_raw: u64, sock: u64) -> bool {
        let fast_tag = (self.tags.status_tag32 & BASE_TAG_MASK).max(1);
        let words = InlineTuple2([atom_raw, sock, 0, 0, 0]);
        let env = Envelope::with_custom_tag(EnvelopeKind::UserInfo, 0, fast_tag, 0, 0, words);
        self.proc_handle.send_envelope_with_kib(owner, 0, env)
    }

    fn pump_active_entry(self: &Arc<Self>, entry: &Arc<ProcTcpEntry>) {
        if !entry.is_active.load(Ordering::Acquire) {
            return;
        }
        entry.repump.store(true, Ordering::Release);
        if entry
            .pumping
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }

        loop {
            entry.repump.store(false, Ordering::Release);
            self.pump_active_once(entry);
            if !entry.repump.load(Ordering::Acquire) || !entry.is_active.load(Ordering::Acquire) {
                entry.pumping.store(false, Ordering::Release);
                if entry.repump.swap(false, Ordering::AcqRel)
                    && entry.is_active.load(Ordering::Acquire)
                    && entry
                        .pumping
                        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                        .is_ok()
                {
                    continue;
                }
                break;
            }
        }
    }

    fn pump_active_once(self: &Arc<Self>, entry: &Arc<ProcTcpEntry>) {
        const ACTIVE_TURN_BUDGET: usize = 32;
        let sock = entry.handle;
        let mut delivered = 0usize;

        while delivered < ACTIVE_TURN_BUDGET {
            if !entry.is_active.load(Ordering::Acquire) || entry.direct.is_closed() {
                return;
            }
            let owner_raw = entry.owner_pid.load(Ordering::Acquire);
            if owner_raw == 0 {
                return;
            }
            let owner_pid = Pid::from_raw(owner_raw);

            // 1. Drain any already-buffered complete frame before issuing another syscall.
            enum FrameStep {
                Delivered { became_passive: bool },
                NeedMoreBytes { packet: ActivePacketKind, max_bytes: usize },
                FrameError(String),
            }

            let step = {
                let mut guard = entry.active.lock().unwrap_or_else(|e| e.into_inner());
                let Some(cfg) = guard.as_mut() else {
                    entry.is_active.store(false, Ordering::Release);
                    return;
                };
                if cfg.packet == ActivePacketKind::Raw && cfg.buf.is_empty() {
                    FrameStep::NeedMoreBytes {
                        packet: cfg.packet,
                        max_bytes: cfg.max_bytes,
                    }
                } else {
                    match extract_active_frame(cfg.packet, cfg.max_bytes, &mut cfg.buf) {
                        Ok(Some(frame_bytes)) => {
                            let (became_passive, notify_passive) = match &mut cfg.credit {
                                ActiveCreditMode::Once => (true, false),
                                ActiveCreditMode::Continuous => (false, false),
                                ActiveCreditMode::Count(rem) => {
                                    *rem = rem.saturating_sub(1);
                                    if *rem == 0 {
                                        (true, true)
                                    } else {
                                        (false, false)
                                    }
                                }
                            };
                            if became_passive {
                                entry.is_active.store(false, Ordering::Release);
                                let prev = guard.take().unwrap();
                                drop(guard);
                                if !prev.buf.is_empty() {
                                    entry.direct.stash_unread(&prev.buf);
                                }
                                entry.direct.clear_hook();
                            } else {
                                drop(guard);
                            }
                            let _ = self.send_tcp_data(owner_pid, sock, frame_bytes);
                            if notify_passive {
                                let _ = self.send_tcp_status(owner_pid, self.atom_tcp_passive, sock);
                            }
                            FrameStep::Delivered { became_passive }
                        }
                        Ok(None) => FrameStep::NeedMoreBytes {
                            packet: cfg.packet,
                            max_bytes: cfg.max_bytes,
                        },
                        Err(err_msg) => {
                            entry.is_active.store(false, Ordering::Release);
                            let _ = guard.take();
                            FrameStep::FrameError(err_msg.to_string())
                        }
                    }
                }
            };

            match step {
                FrameStep::Delivered { became_passive, .. } => {
                    delivered += 1;
                    if became_passive {
                        return;
                    }
                    continue;
                }
                FrameStep::FrameError(msg) => {
                    entry.direct.clear_hook();
                    entry.direct.poison_and_close_write();
                    let _ = self.send_tcp_error(owner_pid, sock, msg);
                    return;
                }
                FrameStep::NeedMoreBytes { packet, max_bytes } => {
                    let read_limit = match packet {
                        ActivePacketKind::Raw => max_bytes.min(65_536),
                        ActivePacketKind::Line => (max_bytes.saturating_add(1)).clamp(64, 65_536),
                        ActivePacketKind::Packet2 => {
                            (max_bytes.saturating_add(2)).clamp(64, 65_536)
                        }
                        ActivePacketKind::Packet4 => {
                            (max_bytes.saturating_add(4)).clamp(64, 65_536)
                        }
                    };
                    let weak_bridge = Arc::downgrade(self);
                    let ticket = DirectReadTicket {
                        invocation: 1,
                        ordinal: 1,
                    };
                    let outcome = entry.direct.try_read_or_arm_active(
                        owner_raw,
                        read_limit,
                        ticket,
                        || {
                            Arc::new(ActivePumpHook {
                                bridge: weak_bridge,
                                handle: sock,
                            })
                        },
                        SharedBytes::from_slice_pooled,
                    );
                    match outcome {
                        DirectReadActiveOutcome::Armed => return,
                        DirectReadActiveOutcome::Fallback => return,
                        DirectReadActiveOutcome::IoError(err_str) => {
                            entry.is_active.store(false, Ordering::Release);
                            {
                                let mut g = entry.active.lock().unwrap_or_else(|e| e.into_inner());
                                *g = None;
                            }
                            entry.direct.clear_hook();
                            let _ = self.send_tcp_error(owner_pid, sock, err_str);
                            return;
                        }
                        DirectReadActiveOutcome::Immediate(chunk) => {
                            if chunk.is_empty() {
                                // Clean EOF!
                                let partial_err = {
                                    let mut g =
                                        entry.active.lock().unwrap_or_else(|e| e.into_inner());
                                    entry.is_active.store(false, Ordering::Release);
                                    g.take().is_some_and(|c| !c.buf.is_empty())
                                };
                                entry.direct.clear_hook();
                                if partial_err {
                                    let _ = self.send_tcp_error(
                                        owner_pid,
                                        sock,
                                        "unexpected EOF mid-frame".into(),
                                    );
                                } else {
                                    let _ =
                                        self.send_tcp_status(owner_pid, self.atom_tcp_closed, sock);
                                }
                                return;
                            }
                            if packet == ActivePacketKind::Raw {
                                let mut guard =
                                    entry.active.lock().unwrap_or_else(|e| e.into_inner());
                                let Some(cfg) = guard.as_mut() else {
                                    entry.direct.stash_unread(chunk.as_slice());
                                    return;
                                };
                                let (became_passive, notify_passive) = match &mut cfg.credit {
                                    ActiveCreditMode::Once => (true, false),
                                    ActiveCreditMode::Continuous => (false, false),
                                    ActiveCreditMode::Count(rem) => {
                                        *rem = rem.saturating_sub(1);
                                        if *rem == 0 {
                                            (true, true)
                                        } else {
                                            (false, false)
                                        }
                                    }
                                };
                                if became_passive {
                                    entry.is_active.store(false, Ordering::Release);
                                    let _ = guard.take();
                                    drop(guard);
                                    entry.direct.clear_hook();
                                } else {
                                    drop(guard);
                                }
                                let _ = self.send_tcp_data(owner_pid, sock, chunk);
                                if notify_passive {
                                    let _ =
                                        self.send_tcp_status(owner_pid, self.atom_tcp_passive, sock);
                                }
                                delivered += 1;
                                if became_passive {
                                    return;
                                }
                            } else {
                                let mut guard =
                                    entry.active.lock().unwrap_or_else(|e| e.into_inner());
                                if let Some(cfg) = guard.as_mut() {
                                    cfg.buf.extend_from_slice(chunk.as_slice());
                                } else {
                                    drop(guard);
                                    entry.direct.stash_unread(chunk.as_slice());
                                    return;
                                }
                            }
                        }
                    }
                }
            }
        }

        // Reached `ACTIVE_TURN_BUDGET` while still active: re-arm `EPOLLIN` or schedule repump!
        if entry.is_active.load(Ordering::Acquire) {
            let owner_raw = entry.owner_pid.load(Ordering::Acquire);
            let has_buf = entry
                .active
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_ref()
                .is_some_and(|c| !c.buf.is_empty());
            if has_buf {
                entry.repump.store(true, Ordering::Release);
            } else if owner_raw != 0 {
                let weak_bridge = Arc::downgrade(self);
                let ticket = DirectReadTicket {
                    invocation: 1,
                    ordinal: 1,
                };
                if let DirectReadActiveOutcome::Immediate(chunk) =
                    entry.direct.try_read_or_arm_active(
                        owner_raw,
                        4096,
                        ticket,
                        || {
                            Arc::new(ActivePumpHook {
                                bridge: weak_bridge,
                                handle: sock,
                            })
                        },
                        SharedBytes::from_slice_pooled,
                    )
                {
                    if chunk.is_empty() {
                        entry.is_active.store(false, Ordering::Release);
                        let _ = entry.active.lock().unwrap_or_else(|e| e.into_inner()).take();
                        let _ = self.send_tcp_status(
                            Pid::from_raw(owner_raw),
                            self.atom_tcp_closed,
                            sock,
                        );
                    } else {
                        entry.direct.stash_unread(chunk.as_slice());
                        entry.repump.store(true, Ordering::Release);
                    }
                }
            }
        }
    }

    // -----------------------------------------------------------------------
    // Passive Stackless TCP Operations (`IoPollOutcome` / `PendingIoOp`)
    // -----------------------------------------------------------------------

    #[inline]
    fn make_passive_hook(&self, pid: Pid) -> Arc<dyn DirectReadHook> {
        Arc::new(PassiveWakeHook {
            proc_handle: self.proc_handle.clone(),
            pid,
        })
    }

    pub(crate) fn connect_start(
        &self,
        owner: Pid,
        addr_str: &str,
        timeout_ms: u64,
    ) -> IoPollOutcome {
        let addr: SocketAddr = match addr_str.parse() {
            Ok(a) => a,
            Err(e) => return IoPollOutcome::ReadyU64(Err(format!("invalid address: {e}"))),
        };
        let slot_guard = match self.slots.acquire() {
            Ok(s) => s,
            Err(e) => return IoPollOutcome::ReadyU64(Err(e.to_string())),
        };
        let ticket = DirectReadTicket {
            invocation: 1,
            ordinal: 1,
        };
        let proc_handle = self.proc_handle.clone();
        let mut allocated_handle = 0u64;
        let arm = DirectTcp::start_direct_connect_sharded(
            addr,
            owner.raw(),
            slot_guard,
            Arc::clone(&self.poller),
            None,
            ticket,
            || {
                Arc::new(PassiveWakeHook {
                    proc_handle,
                    pid: owner,
                })
            },
            |hint| {
                let shard_idx = hint.unwrap_or_else(|| {
                    self.next_shard.fetch_add(1, Ordering::Relaxed)
                }) & self.shard_mask;
                let h = self.alloc_handle_on_shard(shard_idx);
                allocated_handle = h;
                h
            },
        );
        match arm {
            DirectConnectArm::Connected(direct) => {
                let entry = Arc::new(ProcTcpEntry {
                    handle: allocated_handle,
                    direct,
                    owner_pid: AtomicU64::new(owner.raw()),
                    is_active: AtomicBool::new(false),
                    pumping: AtomicBool::new(false),
                    repump: AtomicBool::new(false),
                    active: Mutex::new(None),
                });
                self.insert_stream(entry);
                if !self.proc_handle.attach_owned_resource(
                    owner,
                    allocated_handle,
                    on_proc_socket_owner_exit,
                ) {
                    return IoPollOutcome::ReadyU64(Err("owning process exiting".into()));
                }
                IoPollOutcome::ReadyU64(Ok(allocated_handle))
            }
            DirectConnectArm::Armed(direct) => {
                if timeout_ms == 0 {
                    direct.close_now();
                    if allocated_handle != 0 {
                        self.release_handle(allocated_handle);
                    }
                    return IoPollOutcome::ReadyU64(Err("timed out".into()));
                }
                let entry = Arc::new(ProcTcpEntry {
                    handle: allocated_handle,
                    direct: Arc::clone(&direct),
                    owner_pid: AtomicU64::new(owner.raw()),
                    is_active: AtomicBool::new(false),
                    pumping: AtomicBool::new(false),
                    repump: AtomicBool::new(false),
                    active: Mutex::new(None),
                });
                self.insert_stream(entry);
                if !self.proc_handle.attach_owned_resource(
                    owner,
                    allocated_handle,
                    on_proc_socket_owner_exit,
                ) {
                    return IoPollOutcome::ReadyU64(Err("owning process exiting".into()));
                }
                self.proc_handle
                    .wake_idle_for_io((allocated_handle as usize) & self.shard_mask);
                IoPollOutcome::Armed(PendingIoOp::Connect {
                    handle: allocated_handle,
                    direct,
                })
            }
            DirectConnectArm::Err(e) => {
                if allocated_handle != 0 {
                    self.release_handle(allocated_handle);
                }
                IoPollOutcome::ReadyU64(Err(e.to_string()))
            }
        }
    }

    pub(crate) fn accept_start(
        &self,
        owner: Pid,
        listener_handle: u64,
        timeout_ms: u64,
    ) -> IoPollOutcome {
        let Some(l_entry) = self.get_listener(listener_handle) else {
            return IoPollOutcome::ReadyU64(Err("unknown or closed listener handle".into()));
        };
        self.poll_accept(owner, &l_entry.listener, timeout_ms == 0)
    }

    fn poll_accept(
        &self,
        owner: Pid,
        listener: &Arc<DirectListener>,
        timed_out: bool,
    ) -> IoPollOutcome {
        listener.cancel_direct_acceptor();
        let ticket = DirectReadTicket {
            invocation: 1,
            ordinal: 1,
        };
        match listener.try_accept_or_arm(owner.raw(), None, ticket, || self.make_passive_hook(owner))
        {
            DirectAcceptArm::Immediate(accepted, slot_guard) => {
                let shard_idx = accepted
                    .symmetric_shard_hint()
                    .unwrap_or_else(|| self.next_shard.fetch_add(1, Ordering::Relaxed))
                    & self.shard_mask;
                let sock_handle = self.alloc_handle_on_shard(shard_idx);
                let direct = DirectTcp::from_accepted_direct(
                    accepted,
                    sock_handle,
                    owner.raw(),
                    slot_guard,
                    Arc::clone(&self.poller),
                );
                let entry = Arc::new(ProcTcpEntry {
                    handle: sock_handle,
                    direct,
                    owner_pid: AtomicU64::new(owner.raw()),
                    is_active: AtomicBool::new(false),
                    pumping: AtomicBool::new(false),
                    repump: AtomicBool::new(false),
                    active: Mutex::new(None),
                });
                self.insert_stream(entry);
                if !self.proc_handle.attach_owned_resource(
                    owner,
                    sock_handle,
                    on_proc_socket_owner_exit,
                ) {
                    return IoPollOutcome::ReadyU64(Err("owning process exiting".into()));
                }
                IoPollOutcome::ReadyU64(Ok(sock_handle))
            }
            DirectAcceptArm::Armed => {
                if timed_out {
                    listener.cancel_direct_acceptor();
                    IoPollOutcome::ReadyU64(Err("timed out".into()))
                } else {
                    self.proc_handle
                        .wake_idle_for_io((listener.handle() as usize) & self.shard_mask);
                    IoPollOutcome::Armed(PendingIoOp::Accept {
                        listener: Arc::clone(listener),
                    })
                }
            }
            DirectAcceptArm::Err(e) => IoPollOutcome::ReadyU64(Err(e.to_string())),
            DirectAcceptArm::Fallback => {
                IoPollOutcome::ReadyU64(Err("listener closed or concurrent accept busy".into()))
            }
        }
    }

    pub(crate) fn read_start(
        &self,
        owner: Pid,
        handle: u64,
        max_bytes: u64,
        timeout_ms: u64,
    ) -> IoPollOutcome {
        if max_bytes == 0 || max_bytes > (sockets::MAX_BYTES as u64) {
            return IoPollOutcome::ReadyBytes(Err("invalid socket arguments or byte limits".into()));
        }
        let Some(entry) = self.get_stream(handle) else {
            return IoPollOutcome::ReadyBytes(Err("unknown or closed socket handle".into()));
        };
        if entry.owner_pid.load(Ordering::Acquire) != owner.raw() {
            return IoPollOutcome::ReadyBytes(Err("not current socket controller".into()));
        }
        if entry.is_active.load(Ordering::Acquire) {
            return IoPollOutcome::ReadyBytes(Err(
                "cannot perform passive read on active socket".into(),
            ));
        }
        self.poll_read(owner, &entry.direct, max_bytes as usize, timeout_ms == 0)
    }

    fn poll_read(
        &self,
        owner: Pid,
        direct: &Arc<DirectTcp>,
        max_bytes: usize,
        timed_out: bool,
    ) -> IoPollOutcome {
        direct.cancel_direct_reader();
        let ticket = DirectReadTicket {
            invocation: 1,
            ordinal: 1,
        };
        match direct.try_read_or_arm_with(
            owner.raw(),
            max_bytes,
            ticket,
            || self.make_passive_hook(owner),
            || None,
            SharedBytes::from_slice_pooled,
        ) {
            DirectReadArmWith::Immediate(bytes) => IoPollOutcome::ReadyBytes(Ok(bytes)),
            DirectReadArmWith::Armed => {
                if timed_out {
                    direct.cancel_direct_reader();
                    IoPollOutcome::ReadyBytes(Err("timed out".into()))
                } else {
                    self.proc_handle
                        .wake_idle_for_io((direct.handle() as usize) & self.shard_mask);
                    IoPollOutcome::Armed(PendingIoOp::Read {
                        direct: Arc::clone(direct),
                        max_bytes,
                    })
                }
            }
            DirectReadArmWith::Fallback => {
                IoPollOutcome::ReadyBytes(Err("socket closed or read failed".into()))
            }
        }
    }

    pub(crate) fn read_exact_start(
        &self,
        owner: Pid,
        handle: u64,
        bytes: u64,
        timeout_ms: u64,
    ) -> IoPollOutcome {
        if bytes == 0 || bytes > (sockets::MAX_BYTES as u64) {
            return IoPollOutcome::ReadyBytes(Err("invalid socket arguments or byte limits".into()));
        }
        let Some(entry) = self.get_stream(handle) else {
            return IoPollOutcome::ReadyBytes(Err("unknown or closed socket handle".into()));
        };
        if entry.owner_pid.load(Ordering::Acquire) != owner.raw() {
            return IoPollOutcome::ReadyBytes(Err("not current socket controller".into()));
        }
        if entry.is_active.load(Ordering::Acquire) {
            return IoPollOutcome::ReadyBytes(Err(
                "cannot perform passive read on active socket".into(),
            ));
        }
        self.poll_read_exact(
            owner,
            &entry.direct,
            bytes as usize,
            Vec::new(),
            timeout_ms == 0,
        )
    }

    fn poll_read_exact(
        &self,
        owner: Pid,
        direct: &Arc<DirectTcp>,
        target_bytes: usize,
        mut buf: Vec<u8>,
        timed_out: bool,
    ) -> IoPollOutcome {
        direct.cancel_direct_reader();
        let ticket = DirectReadTicket {
            invocation: 1,
            ordinal: 1,
        };
        match direct.try_read_mode_or_arm(
            owner.raw(),
            target_bytes,
            &DirectReadMode::Exact,
            &mut buf,
            None,
            ticket,
            || self.make_passive_hook(owner),
        ) {
            DirectModeReadArm::Complete(Some(out)) => {
                IoPollOutcome::ReadyBytes(Ok(SharedBytes::from_vec(out)))
            }
            DirectModeReadArm::Complete(None) => {
                IoPollOutcome::ReadyBytes(Err("unexpected EOF".into()))
            }
            DirectModeReadArm::More => IoPollOutcome::YieldMore(PendingIoOp::ReadExact {
                direct: Arc::clone(direct),
                target_bytes,
                buf,
            }),
            DirectModeReadArm::Armed => {
                if timed_out {
                    direct.cancel_direct_reader();
                    if !buf.is_empty() {
                        direct.close_now();
                    }
                    IoPollOutcome::ReadyBytes(Err("timed out".into()))
                } else {
                    self.proc_handle
                        .wake_idle_for_io((direct.handle() as usize) & self.shard_mask);
                    IoPollOutcome::Armed(PendingIoOp::ReadExact {
                        direct: Arc::clone(direct),
                        target_bytes,
                        buf,
                    })
                }
            }
            DirectModeReadArm::Err(e) => IoPollOutcome::ReadyBytes(Err(e.to_string())),
            DirectModeReadArm::Fallback => {
                IoPollOutcome::ReadyBytes(Err("socket closed or read failed".into()))
            }
        }
    }

    pub(crate) fn read_packet_start(
        &self,
        owner: Pid,
        handle: u64,
        mode_code: u64,
        delim: &[u8],
        max_bytes: u64,
        timeout_ms: u64,
    ) -> IoPollOutcome {
        if max_bytes == 0 || max_bytes > (sockets::MAX_BYTES as u64) {
            return IoPollOutcome::ReadyOptBytes(Err(
                "invalid socket arguments or byte limits".into()
            ));
        }
        let kind = match PacketReadKind::from_code(mode_code, delim) {
            Ok(k) => k,
            Err(e) => return IoPollOutcome::ReadyOptBytes(Err(e)),
        };
        let Some(entry) = self.get_stream(handle) else {
            return IoPollOutcome::ReadyOptBytes(Err("unknown or closed socket handle".into()));
        };
        if entry.owner_pid.load(Ordering::Acquire) != owner.raw() {
            return IoPollOutcome::ReadyOptBytes(Err("not current socket controller".into()));
        }
        if entry.is_active.load(Ordering::Acquire) {
            return IoPollOutcome::ReadyOptBytes(Err(
                "cannot perform passive read on active socket".into(),
            ));
        }
        self.poll_read_packet(
            owner,
            &entry.direct,
            kind,
            max_bytes as usize,
            Vec::new(),
            [0; 4],
            0,
            None,
            timeout_ms == 0,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn poll_read_packet(
        &self,
        owner: Pid,
        direct: &Arc<DirectTcp>,
        kind: PacketReadKind,
        max_bytes: usize,
        mut buf: Vec<u8>,
        mut frame_hdr: [u8; 4],
        mut hdr_used: u8,
        mut body_len: Option<usize>,
        timed_out: bool,
    ) -> IoPollOutcome {
        direct.cancel_direct_reader();
        let ticket = DirectReadTicket {
            invocation: 1,
            ordinal: 1,
        };

        // `Line` and `Until` use `DirectTcp::try_read_mode_or_arm` directly (in-place `StreamBuf` framing!).
        if matches!(kind, PacketReadKind::Line | PacketReadKind::Until(_)) {
            let mode = match &kind {
                PacketReadKind::Line => DirectReadMode::Line,
                PacketReadKind::Until(d) => DirectReadMode::Until(d.clone()),
                _ => unreachable!(),
            };
            return match direct.try_read_mode_or_arm(
                owner.raw(),
                max_bytes,
                &mode,
                &mut buf,
                None,
                ticket,
                || self.make_passive_hook(owner),
            ) {
                DirectModeReadArm::Complete(opt) => {
                    IoPollOutcome::ReadyOptBytes(Ok(opt.map(SharedBytes::from_vec)))
                }
                DirectModeReadArm::More => IoPollOutcome::YieldMore(PendingIoOp::ReadPacket {
                    direct: Arc::clone(direct),
                    kind,
                    max_bytes,
                    buf,
                    frame_hdr,
                    hdr_used,
                    body_len,
                }),
                DirectModeReadArm::Armed => {
                    if timed_out {
                        direct.cancel_direct_reader();
                        if !buf.is_empty() {
                            direct.close_now();
                        }
                        IoPollOutcome::ReadyOptBytes(Err("timed out".into()))
                    } else {
                        self.proc_handle
                            .wake_idle_for_io((direct.handle() as usize) & self.shard_mask);
                        IoPollOutcome::Armed(PendingIoOp::ReadPacket {
                            direct: Arc::clone(direct),
                            kind,
                            max_bytes,
                            buf,
                            frame_hdr,
                            hdr_used,
                            body_len,
                        })
                    }
                }
                DirectModeReadArm::Err(e) => IoPollOutcome::ReadyOptBytes(Err(e.to_string())),
                DirectModeReadArm::Fallback => {
                    IoPollOutcome::ReadyOptBytes(Err("socket closed or read failed".into()))
                }
            };
        }

        // `Packet2` (`hdr_width = 2`) and `Packet4` (`hdr_width = 4`):
        let hdr_width = if matches!(kind, PacketReadKind::Packet2) {
            2usize
        } else {
            4usize
        };
        {
            if body_len.is_none() {
                while (hdr_used as usize) < hdr_width {
                    let rem_hdr = hdr_width - (hdr_used as usize);
                    match direct.try_read_or_arm_with(
                        owner.raw(),
                        rem_hdr,
                        ticket,
                        || self.make_passive_hook(owner),
                        || None,
                        |s| {
                            let mut tmp = ([0u8; 4], 0usize);
                            tmp.0[..s.len()].copy_from_slice(s);
                            tmp.1 = s.len();
                            tmp
                        },
                    ) {
                        DirectReadArmWith::Immediate((chunk, n)) => {
                            if n == 0 {
                                if hdr_used == 0 {
                                    return IoPollOutcome::ReadyOptBytes(Ok(None));
                                }
                                direct.poison_and_close_write();
                                return IoPollOutcome::ReadyOptBytes(Err(
                                    "unexpected EOF in frame header".into(),
                                ));
                            }
                            let u = hdr_used as usize;
                            frame_hdr[u..u + n].copy_from_slice(&chunk[..n]);
                            hdr_used += n as u8;
                        }
                        DirectReadArmWith::Armed => {
                            if timed_out {
                                direct.cancel_direct_reader();
                                if hdr_used != 0 {
                                    direct.close_now();
                                }
                                return IoPollOutcome::ReadyOptBytes(Err("timed out".into()));
                            }
                            self.proc_handle
                                .wake_idle_for_io((direct.handle() as usize) & self.shard_mask);
                            return IoPollOutcome::Armed(PendingIoOp::ReadPacket {
                                direct: Arc::clone(direct),
                                kind,
                                max_bytes,
                                buf,
                                frame_hdr,
                                hdr_used,
                                body_len,
                            });
                        }
                        DirectReadArmWith::Fallback => {
                            return IoPollOutcome::ReadyOptBytes(Err(
                                "socket closed or read failed".into(),
                            ));
                        }
                    }
                }
                let flen = if hdr_width == 2 {
                    u16::from_be_bytes([frame_hdr[0], frame_hdr[1]]) as usize
                } else {
                    u32::from_be_bytes(frame_hdr) as usize
                };
                if flen > max_bytes {
                    direct.poison_and_close_write();
                    return IoPollOutcome::ReadyOptBytes(Err(
                        "frame exceeds maximum byte limit".into()
                    ));
                }
                if flen == 0 {
                    return IoPollOutcome::ReadyOptBytes(Ok(Some(SharedBytes::default())));
                }
                buf.reserve(flen);
                body_len = Some(flen);
            }

            let target = body_len.unwrap();
            match direct.try_read_mode_or_arm(
                owner.raw(),
                target,
                &DirectReadMode::Exact,
                &mut buf,
                None,
                ticket,
                || self.make_passive_hook(owner),
            ) {
                DirectModeReadArm::Complete(Some(out)) => {
                    IoPollOutcome::ReadyOptBytes(Ok(Some(SharedBytes::from_vec(out))))
                }
                DirectModeReadArm::Complete(None) => {
                    IoPollOutcome::ReadyOptBytes(Err("unexpected EOF in frame body".into()))
                }
                DirectModeReadArm::More => IoPollOutcome::YieldMore(PendingIoOp::ReadPacket {
                    direct: Arc::clone(direct),
                    kind,
                    max_bytes,
                    buf,
                    frame_hdr,
                    hdr_used,
                    body_len,
                }),
                DirectModeReadArm::Armed => {
                    if timed_out {
                        direct.cancel_direct_reader();
                        direct.close_now();
                        return IoPollOutcome::ReadyOptBytes(Err("timed out".into()));
                    }
                    self.proc_handle
                        .wake_idle_for_io((direct.handle() as usize) & self.shard_mask);
                    IoPollOutcome::Armed(PendingIoOp::ReadPacket {
                        direct: Arc::clone(direct),
                        kind,
                        max_bytes,
                        buf,
                        frame_hdr,
                        hdr_used,
                        body_len,
                    })
                }
                DirectModeReadArm::Err(e) => IoPollOutcome::ReadyOptBytes(Err(e.to_string())),
                DirectModeReadArm::Fallback => {
                    IoPollOutcome::ReadyOptBytes(Err("socket closed or read failed".into()))
                }
            }
        }
    }

    pub(crate) fn write_start(
        &self,
        owner: Pid,
        handle: u64,
        bytes: SharedBytes,
        timeout_ms: u64,
    ) -> IoPollOutcome {
        let len = bytes.len();
        if len > sockets::MAX_BYTES {
            return IoPollOutcome::ReadyU64(Err("write exceeds maximum socket byte limit".into()));
        }
        let Some(entry) = self.get_stream(handle) else {
            return IoPollOutcome::ReadyU64(Err("unknown or closed socket handle".into()));
        };
        if entry.owner_pid.load(Ordering::Acquire) != owner.raw() {
            return IoPollOutcome::ReadyU64(Err("not current socket controller".into()));
        }
        self.poll_write(owner, &entry.direct, bytes, 0, len as u64, timeout_ms == 0)
    }

    pub(crate) fn write_packet_start(
        &self,
        owner: Pid,
        handle: u64,
        mode_code: u64,
        payload: SharedBytes,
        timeout_ms: u64,
    ) -> IoPollOutcome {
        let reported = payload.len();
        if reported > sockets::MAX_BYTES {
            return IoPollOutcome::ReadyU64(Err("write exceeds maximum socket byte limit".into()));
        }
        let Some(entry) = self.get_stream(handle) else {
            return IoPollOutcome::ReadyU64(Err("unknown or closed socket handle".into()));
        };
        if entry.owner_pid.load(Ordering::Acquire) != owner.raw() {
            return IoPollOutcome::ReadyU64(Err("not current socket controller".into()));
        }
        let framed = match mode_code {
            1 => {
                if payload.as_slice().contains(&b'\n') {
                    return IoPollOutcome::ReadyU64(Err(
                        "line packet payload cannot contain LF".into(),
                    ));
                }
                let mut v = Vec::with_capacity(reported + 1);
                v.extend_from_slice(payload.as_slice());
                v.push(b'\n');
                SharedBytes::from_vec(v)
            }
            2 => {
                if reported > usize::from(u16::MAX) {
                    return IoPollOutcome::ReadyU64(Err(
                        "2-byte frame exceeds 65535 bytes".into()
                    ));
                }
                let mut v = Vec::with_capacity(2 + reported);
                v.extend_from_slice(&(reported as u16).to_be_bytes());
                v.extend_from_slice(payload.as_slice());
                SharedBytes::from_vec(v)
            }
            4 => {
                let mut v = Vec::with_capacity(4 + reported);
                v.extend_from_slice(&(reported as u32).to_be_bytes());
                v.extend_from_slice(payload.as_slice());
                SharedBytes::from_vec(v)
            }
            _ => return IoPollOutcome::ReadyU64(Err("invalid packet framing mode".into())),
        };
        self.poll_write(
            owner,
            &entry.direct,
            framed,
            0,
            reported as u64,
            timeout_ms == 0,
        )
    }

    fn poll_write(
        &self,
        owner: Pid,
        direct: &Arc<DirectTcp>,
        bytes: SharedBytes,
        written: usize,
        reported_len: u64,
        timed_out: bool,
    ) -> IoPollOutcome {
        direct.cancel_direct_writer();
        let ticket = DirectReadTicket {
            invocation: 1,
            ordinal: 1,
        };
        match direct.try_write_or_arm(
            owner.raw(),
            bytes.as_slice(),
            written,
            sockets::MAX_BYTES,
            ticket,
            || self.make_passive_hook(owner),
            || None,
        ) {
            DirectWriteArm::Complete(_) => IoPollOutcome::ReadyU64(Ok(reported_len)),
            DirectWriteArm::More {
                written: next_written,
            } => IoPollOutcome::YieldMore(PendingIoOp::Write {
                direct: Arc::clone(direct),
                bytes,
                written: next_written,
                reported_len,
            }),
            DirectWriteArm::Armed {
                written: next_written,
            } => {
                if timed_out {
                    direct.cancel_direct_writer();
                    if next_written > 0 {
                        direct.close_now();
                    }
                    IoPollOutcome::ReadyU64(Err("timed out".into()))
                } else {
                    self.proc_handle
                        .wake_idle_for_io((direct.handle() as usize) & self.shard_mask);
                    IoPollOutcome::Armed(PendingIoOp::Write {
                        direct: Arc::clone(direct),
                        bytes,
                        written: next_written,
                        reported_len,
                    })
                }
            }
            DirectWriteArm::Fallback {
                written: next_written,
            } => {
                if next_written > 0 {
                    direct.close_now();
                }
                IoPollOutcome::ReadyU64(Err("socket closed or write failed".into()))
            }
        }
    }

    pub(crate) fn resume_pending_op(
        &self,
        owner: Pid,
        op: PendingIoOp,
        timed_out: bool,
    ) -> IoPollOutcome {
        match op {
            PendingIoOp::Connect { handle, direct } => {
                direct.cancel_direct_writer();
                let ticket = DirectReadTicket {
                    invocation: 1,
                    ordinal: 1,
                };
                match direct.resume_direct_connect(None, ticket) {
                    DirectConnectResume::Connected => IoPollOutcome::ReadyU64(Ok(handle)),
                    DirectConnectResume::Armed => {
                        if timed_out {
                            let _ = self.close(owner, handle);
                            IoPollOutcome::ReadyU64(Err("timed out".into()))
                        } else {
                            self.proc_handle
                                .wake_idle_for_io((handle as usize) & self.shard_mask);
                            IoPollOutcome::Armed(PendingIoOp::Connect { handle, direct })
                        }
                    }
                    DirectConnectResume::Err(e) => {
                        let _ = self.close(owner, handle);
                        IoPollOutcome::ReadyU64(Err(e.to_string()))
                    }
                }
            }
            PendingIoOp::Accept { listener } => self.poll_accept(owner, &listener, timed_out),
            PendingIoOp::Read { direct, max_bytes } => {
                self.poll_read(owner, &direct, max_bytes, timed_out)
            }
            PendingIoOp::ReadExact {
                direct,
                target_bytes,
                buf,
            } => self.poll_read_exact(owner, &direct, target_bytes, buf, timed_out),
            PendingIoOp::ReadPacket {
                direct,
                kind,
                max_bytes,
                buf,
                frame_hdr,
                hdr_used,
                body_len,
            } => self.poll_read_packet(
                owner, &direct, kind, max_bytes, buf, frame_hdr, hdr_used, body_len, timed_out,
            ),
            PendingIoOp::Write {
                direct,
                bytes,
                written,
                reported_len,
            } => self.poll_write(owner, &direct, bytes, written, reported_len, timed_out),
        }
    }

    #[inline]
    fn dispatch_events(&self, events: &[MaybeUninit<DirectPollEvent>], n: usize) -> bool {
        let mut woken = false;
        for slot in &events[..n] {
            let ev = unsafe { slot.assume_init() };
            if let Some(entry) = self.get_stream(ev.handle) {
                if ev.readable && entry.direct.wake_direct_reader(true, false) {
                    woken = true;
                }
                if ev.writable && entry.direct.wake_direct_writer(true, false) {
                    woken = true;
                }
            } else if ev.readable {
                if let Some(l_entry) = self.get_listener(ev.handle) {
                    if l_entry.listener.wake_direct_acceptor(true, false) {
                        woken = true;
                    }
                }
            }
        }
        woken
    }
}

impl cel_scheduler::IdlePollHook for ProcIoBridge {
    fn poll_home_nonblocking(&self, worker_index: usize) -> bool {
        let mut events = [MaybeUninit::<DirectPollEvent>::uninit(); 256];
        let n = self
            .poller
            .poll_home_nonblocking_events_uninit(worker_index, &mut events);
        n > 0 && self.dispatch_events(&events, n)
    }

    fn poll_nonblocking(&self, worker_index: usize) -> bool {
        let mut events = [MaybeUninit::<DirectPollEvent>::uninit(); 256];
        let n = self
            .poller
            .poll_nonblocking_events_uninit(worker_index, &mut events);
        n > 0 && self.dispatch_events(&events, n)
    }

    fn poll_blocking(
        &self,
        worker_index: usize,
        timeout_ms: i32,
        should_park: &dyn Fn() -> bool,
    ) -> Option<bool> {
        let mut events = [MaybeUninit::<DirectPollEvent>::uninit(); 256];
        let n = self.poller.poll_blocking_events_uninit(
            worker_index,
            &mut events,
            timeout_ms,
            should_park,
        )?;
        Some(n > 0 && self.dispatch_events(&events, n))
    }

    fn wake(&self) {
        self.poller.wake();
    }

    fn wake_worker(&self, worker_index: usize) {
        self.poller.wake_worker(worker_index);
    }
}

fn extract_active_frame(
    packet: ActivePacketKind,
    max_bytes: usize,
    buf: &mut Vec<u8>,
) -> io::Result<Option<SharedBytes>> {
    match packet {
        ActivePacketKind::Raw => {
            if buf.is_empty() {
                return Ok(None);
            }
            let take = buf.len().min(max_bytes);
            let out = SharedBytes::from_slice_pooled(&buf[..take]);
            buf.drain(..take);
            Ok(Some(out))
        }
        ActivePacketKind::Line => {
            if let Some(pos) = buf.iter().position(|&b| b == b'\n') {
                if pos > max_bytes {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "line exceeds maximum byte limit",
                    ));
                }
                let out = SharedBytes::from_slice_pooled(&buf[..pos]);
                buf.drain(..=pos);
                Ok(Some(out))
            } else if buf.len() > max_bytes {
                Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "line exceeds maximum byte limit",
                ))
            } else {
                Ok(None)
            }
        }
        ActivePacketKind::Packet2 => {
            if buf.len() < 2 {
                return Ok(None);
            }
            let len = u16::from_be_bytes([buf[0], buf[1]]) as usize;
            if len > max_bytes {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "frame exceeds maximum byte limit",
                ));
            }
            if buf.len() < 2 + len {
                return Ok(None);
            }
            let out = SharedBytes::from_slice_pooled(&buf[2..2 + len]);
            buf.drain(..2 + len);
            Ok(Some(out))
        }
        ActivePacketKind::Packet4 => {
            if buf.len() < 4 {
                return Ok(None);
            }
            let len = u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;
            if len > max_bytes {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "frame exceeds maximum byte limit",
                ));
            }
            if buf.len() < 4 + len {
                return Ok(None);
            }
            let out = SharedBytes::from_slice_pooled(&buf[4..4 + len]);
            buf.drain(..4 + len);
            Ok(Some(out))
        }
    }
}
