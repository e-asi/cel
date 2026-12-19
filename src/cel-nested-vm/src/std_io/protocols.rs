use super::*;
use std::any::Any;
use std::collections::HashSet;
use std::sync::OnceLock;

mod http2;
mod http3;
mod http_fields;
mod port;
mod udp;
mod ws;
#[cfg(target_os = "linux")]
pub(crate) type DirectWsSession = ws::Session;

type FastU64Set = HashSet<u64, std::hash::BuildHasherDefault<FastU64Hasher>>;
type FastU64Map<V> = HashMap<u64, V, std::hash::BuildHasherDefault<FastU64Hasher>>;
type ChildSet = Arc<std::sync::Mutex<FastU64Set>>;

#[repr(align(64))]
struct ProtocolShard {
    entries: std::sync::RwLock<FastU64Map<Entry>>,
}

#[repr(align(64))]
struct ActorShard {
    handles: std::sync::Mutex<FastU64Map<FastU64Set>>,
}

struct ProtocolTable {
    shards: Box<[ProtocolShard]>,
    actor_shards: Box<[ActorShard]>,
    shard_mask: usize,
    count: AtomicUsize,
    next_id: AtomicU64,
    has_scoped: AtomicBool,
    scoped: std::sync::Mutex<FastU64Set>,
}

impl Default for ProtocolTable {
    fn default() -> Self {
        Self::for_workers(16)
    }
}

impl ProtocolTable {
    fn for_workers(workers: usize) -> Self {
        let count = socket_shards_for_workers(workers);
        let shards = (0..count)
            .map(|_| ProtocolShard {
                entries: std::sync::RwLock::new(HashMap::default()),
            })
            .collect::<Vec<_>>()
            .into_boxed_slice();
        let actor_shards = (0..count)
            .map(|_| ActorShard {
                handles: std::sync::Mutex::new(HashMap::default()),
            })
            .collect::<Vec<_>>()
            .into_boxed_slice();
        Self {
            shards,
            actor_shards,
            shard_mask: count - 1,
            count: AtomicUsize::new(0),
            next_id: AtomicU64::new(1),
            has_scoped: AtomicBool::new(false),
            scoped: std::sync::Mutex::new(HashSet::default()),
        }
    }

    #[inline]
    fn shard(&self, id: u64) -> &ProtocolShard {
        let h = id.wrapping_mul(0x9e37_79b9_7f4a_7c15);
        &self.shards[((h ^ (h >> 32)) as usize) & self.shard_mask]
    }

    #[inline]
    fn actor_shard(&self, actor_id: u64) -> &ActorShard {
        let h = actor_id.wrapping_mul(0x9e37_79b9_7f4a_7c15);
        &self.actor_shards[((h ^ (h >> 32)) as usize) & self.shard_mask]
    }

    #[inline]
    fn alloc_id(&self) -> u64 {
        let seq = self.next_id.fetch_add(1, Ordering::Relaxed);
        seq | (1u64 << 63)
    }

    #[cfg(test)]
    fn contains_key(&self, id: u64) -> bool {
        self.shard(id)
            .entries
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(&id)
    }

    fn len(&self) -> usize {
        self.count.load(Ordering::Acquire)
    }

    fn index_actor_handle(&self, actor_id: u64, id: u64) {
        if actor_id == 0 {
            return;
        }
        let mut map = self
            .actor_shard(actor_id)
            .handles
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        map.entry(actor_id).or_default().insert(id);
    }

    fn unindex_actor_handle(&self, actor_id: u64, id: u64) {
        if actor_id == 0 {
            return;
        }
        let mut map = self
            .actor_shard(actor_id)
            .handles
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(set) = map.get_mut(&actor_id) {
            set.remove(&id);
            if set.is_empty() {
                map.remove(&actor_id);
            }
        }
    }

    fn index_scoped(&self, id: u64) {
        let mut scoped = self.scoped.lock().unwrap_or_else(|e| e.into_inner());
        scoped.insert(id);
        self.has_scoped.store(true, Ordering::Release);
    }

    fn unindex_scoped(&self, id: u64) {
        if !self.has_scoped.load(Ordering::Acquire) {
            return;
        }
        let mut scoped = self.scoped.lock().unwrap_or_else(|e| e.into_inner());
        scoped.remove(&id);
        if scoped.is_empty() {
            self.has_scoped.store(false, Ordering::Release);
        }
    }

    /// Clean up reverse indices and active child streams for an already-removed entry.
    /// Never acquires a shard lock while holding any secondary mutex.
    fn finish_removed(&self, id: u64, removed: Entry) {
        removed.closed.send_replace(true);
        if let Some(owner) = &removed.owner {
            self.unindex_actor_handle(owner.actor_id, id);
            if owner.scope.is_some() {
                self.unindex_scoped(id);
            }
        }
        if let Some(parent_children) = &removed.parent_children {
            let mut set = parent_children.lock().unwrap_or_else(|e| e.into_inner());
            set.remove(&id);
        }
        if let Some(children_lock) = removed.children.get() {
            let child_ids: Vec<u64> = {
                let mut set = children_lock.lock().unwrap_or_else(|e| e.into_inner());
                set.drain().collect()
            };
            for child_id in child_ids {
                self.remove_entry(child_id);
            }
        }
    }

    fn remove_entry(&self, id: u64) -> bool {
        let removed = {
            let mut map = self
                .shard(id)
                .entries
                .write()
                .unwrap_or_else(|e| e.into_inner());
            let entry = map.remove(&id);
            if entry.is_some() {
                self.count.fetch_sub(1, Ordering::Relaxed);
            }
            entry
        };
        if let Some(entry) = removed {
            self.finish_removed(id, entry);
            true
        } else {
            false
        }
    }

    fn close_if_owned(&self, id: u64, module: &'static str, actor_id: u64) {
        let removed = {
            let mut map = self
                .shard(id)
                .entries
                .write()
                .unwrap_or_else(|e| e.into_inner());
            let matches = map.get(&id).is_some_and(|entry| {
                entry.module == module
                    && entry
                        .owner
                        .as_ref()
                        .is_some_and(|owner| owner.actor_id == actor_id)
            });
            if matches {
                let entry = map.remove(&id);
                if entry.is_some() {
                    self.count.fetch_sub(1, Ordering::Relaxed);
                }
                entry
            } else {
                None
            }
        };
        if let Some(entry) = removed {
            self.finish_removed(id, entry);
        }
    }

    fn retire_actor(&self, actor_id: u64) {
        if actor_id == 0 {
            return;
        }
        let ids: Vec<u64> = {
            let mut map = self
                .actor_shard(actor_id)
                .handles
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            map.remove(&actor_id)
                .map(|set| set.into_iter().collect())
                .unwrap_or_default()
        };
        for id in ids {
            let removed = {
                let mut map = self
                    .shard(id)
                    .entries
                    .write()
                    .unwrap_or_else(|e| e.into_inner());
                let still_owned = map.get(&id).is_some_and(|entry| {
                    entry
                        .owner
                        .as_ref()
                        .is_some_and(|o| o.actor_id == actor_id)
                });
                if still_owned {
                    let entry = map.remove(&id);
                    if entry.is_some() {
                        self.count.fetch_sub(1, Ordering::Relaxed);
                    }
                    entry
                } else {
                    None
                }
            };
            if let Some(entry) = removed {
                self.finish_removed(id, entry);
            }
        }
    }

    fn sweep_expired_scoped(&self) {
        if !self.has_scoped.load(Ordering::Acquire) {
            return;
        }
        let candidates: Vec<u64> = {
            let scoped = self.scoped.lock().unwrap_or_else(|e| e.into_inner());
            scoped.iter().copied().collect()
        };
        for id in candidates {
            let expired = {
                let map = self
                    .shard(id)
                    .entries
                    .read()
                    .unwrap_or_else(|e| e.into_inner());
                match map.get(&id) {
                    Some(entry) => entry.owner.as_ref().is_some_and(|o| o.expired()),
                    None => {
                        drop(map);
                        self.unindex_scoped(id);
                        false
                    }
                }
            };
            if expired {
                self.remove_entry(id);
            }
        }
    }

    fn clear(&self) {
        for shard in &self.shards {
            let entries: Vec<Entry> = {
                let mut map = shard.entries.write().unwrap_or_else(|e| e.into_inner());
                let removed = map.len();
                let drained = map.drain().map(|(_, e)| e).collect();
                if removed != 0 {
                    self.count.fetch_sub(removed, Ordering::Relaxed);
                }
                drained
            };
            for entry in entries {
                entry.closed.send_replace(true);
            }
        }
        for actor_shard in &self.actor_shards {
            actor_shard
                .handles
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clear();
        }
        {
            let mut scoped = self.scoped.lock().unwrap_or_else(|e| e.into_inner());
            scoped.clear();
            self.has_scoped.store(false, Ordering::Release);
        }
    }
}

type Resources = Arc<ProtocolTable>;
type Payload = Arc<dyn Any + Send + Sync>;

struct Entry {
    _slot: sockets::SocketSlot,
    module: &'static str,
    owner: Option<Arc<SocketOwner>>,
    payload: Payload,
    parent: Option<u64>,
    /// Lazily allocated active-children set (only initialized on parent sessions).
    children: OnceLock<ChildSet>,
    /// Back-reference to the parent's active-children set so closing a child
    /// removes it in O(1) with zero memory leak over long-lived sessions.
    parent_children: Option<ChildSet>,
    closed: tokio::sync::watch::Sender<bool>,
}

/// Resources created by this operation stay provisional until publication.
pub(super) struct Context {
    table: Resources,
    module: &'static str,
    owner: Option<Arc<SocketOwner>>,
    parent: Option<u64>,
    slots: sockets::SocketSlots,
    direct_poller: Option<Arc<sockets::DirectPoller>>,
    tick: Option<tokio::sync::watch::Sender<u64>>,
    bytes: usize,
    created: Vec<u64>,
    owner_only: bool,
}

impl Context {
    fn owns(&self, entry: &Entry) -> bool {
        match (&self.owner, &entry.owner) {
            (Some(caller), Some(owner)) => caller.actor_id == owner.actor_id,
            (None, None) => true,
            _ => false,
        }
    }

    fn limit(&self) -> usize {
        self.bytes
    }

    fn tick_receiver(&self) -> Option<tokio::sync::watch::Receiver<u64>> {
        self.tick.as_ref().map(|t| t.subscribe())
    }

    #[cfg(target_os = "linux")]
    pub(super) fn direct_poller(&self) -> Option<Arc<sockets::DirectPoller>> {
        self.direct_poller.clone()
    }

    fn insert<T: Any + Send + Sync>(&mut self, value: T) -> Result<Value, String> {
        self.insert_with(|_| Ok(value))
    }

    fn insert_with<T: Any + Send + Sync, F: FnOnce(u64) -> Result<T, String>>(
        &mut self,
        build: F,
    ) -> Result<Value, String> {
        let slot = self.slots.acquire().map_err(|e| e.to_string())?;
        let parent_link = if let Some(pid) = self.parent {
            let map = self
                .table
                .shard(pid)
                .entries
                .read()
                .unwrap_or_else(|e| e.into_inner());
            let Some(parent_entry) = map.get(&pid) else {
                return Err("parent session closed".into());
            };
            let set = Arc::clone(
                parent_entry
                    .children
                    .get_or_init(|| Arc::new(std::sync::Mutex::new(HashSet::default()))),
            );
            let closed = parent_entry.closed.clone();
            Some((set, closed))
        } else {
            None
        };

        let id = self.table.alloc_id();
        let value = build(id)?;
        let actor_id = self.owner.as_ref().map_or(0, |o| o.actor_id);
        let is_scoped = self.owner.as_ref().is_some_and(|o| o.scope.is_some());
        let entry = Entry {
            _slot: slot,
            module: self.module,
            owner: self.owner.clone(),
            payload: Arc::new(value),
            parent: self.parent,
            children: OnceLock::new(),
            parent_children: parent_link.as_ref().map(|(set, _)| Arc::clone(set)),
            closed: tokio::sync::watch::channel(false).0,
        };
        {
            let mut map = self
                .table
                .shard(id)
                .entries
                .write()
                .unwrap_or_else(|e| e.into_inner());
            map.insert(id, entry);
            self.table.count.fetch_add(1, Ordering::Relaxed);
        }
        if actor_id != 0 {
            self.table.index_actor_handle(actor_id, id);
        }
        if is_scoped {
            self.table.index_scoped(id);
        }
        if let Some((parent_children, parent_closed)) = parent_link {
            let attached = {
                let mut set = parent_children.lock().unwrap_or_else(|e| e.into_inner());
                if *parent_closed.borrow() {
                    false
                } else {
                    set.insert(id);
                    true
                }
            };
            if !attached {
                self.table.remove_entry(id);
                return Err("parent session closed".into());
            }
        }
        self.created.push(id);
        Ok(Value::U64(id))
    }

    fn get<T: Any + Send + Sync>(&self, id: u64) -> Result<Arc<T>, String> {
        self.table
            .shard(id)
            .entries
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(&id)
            .filter(|entry| entry.module == self.module && (!self.owner_only || self.owns(entry)))
            .and_then(|entry| entry.payload.clone().downcast::<T>().ok())
            .ok_or_else(|| "unknown protocol handle or incorrect handle kind".into())
    }

    fn close(&self, id: u64) -> Result<bool, String> {
        let removed = {
            let mut map = self
                .table
                .shard(id)
                .entries
                .write()
                .unwrap_or_else(|e| e.into_inner());
            let Some(entry) = map.get(&id).filter(|entry| entry.module == self.module) else {
                return Ok(false);
            };
            if !self.owns(entry) {
                return Err("only the controlling Actor can close this protocol handle".into());
            }
            let entry = map.remove(&id);
            if entry.is_some() {
                self.table.count.fetch_sub(1, Ordering::Relaxed);
            }
            entry
        };
        if let Some(entry) = removed {
            self.table.finish_removed(id, entry);
            Ok(true)
        } else {
            Ok(false)
        }
    }

    #[cfg(test)]
    fn test(module: &'static str, limit: usize) -> Self {
        Self {
            table: Default::default(),
            module,
            owner: None,
            parent: None,
            slots: sockets::SocketSlots::new(32),
            direct_poller: sockets::DirectPoller::new().ok().map(Arc::new),
            tick: None,
            bytes: limit,
            created: vec![],
            owner_only: false,
        }
    }

    pub(super) fn publish(&mut self) {
        self.created.clear();
    }
}

impl Drop for Context {
    fn drop(&mut self) {
        for id in self.created.drain(..) {
            self.table.remove_entry(id);
        }
    }
}

/// Lock-free / sharded protocol hub shared directly across all Cel workers.
/// Eliminates the Shard-0 single-thread funnel, `Vec<Pending>` O(N) polling,
/// per-op `oneshot::channel`, and periodic full-table retirement scans.
pub(super) struct ActiveOpGuard {
    active: Arc<AtomicUsize>,
}

impl Drop for ActiveOpGuard {
    fn drop(&mut self) {
        self.active.fetch_sub(1, Ordering::AcqRel);
    }
}

pub(super) struct ProtocolHub {
    table: Resources,
    slots: sockets::SocketSlots,
    direct_poller: Arc<sockets::DirectPoller>,
    workers: usize,
    active_ports: Arc<AtomicUsize>,
    shutdown: tokio::sync::watch::Sender<bool>,
    tick: tokio::sync::watch::Sender<u64>,
    tick_started: AtomicBool,
    active_async_ops: Arc<AtomicUsize>,
    tick_wake: Arc<tokio::sync::Notify>,
    has_deferred: AtomicBool,
    deferred_replies: std::sync::Mutex<VecDeque<Completed>>,
}

impl ProtocolHub {
    pub(super) fn new(
        slots: sockets::SocketSlots,
        direct_poller: Arc<sockets::DirectPoller>,
        workers: usize,
    ) -> Self {
        Self {
            table: Arc::new(ProtocolTable::for_workers(workers)),
            slots,
            direct_poller,
            workers: workers.max(1),
            active_ports: Arc::new(AtomicUsize::new(0)),
            shutdown: tokio::sync::watch::channel(false).0,
            tick: tokio::sync::watch::channel(0u64).0,
            tick_started: AtomicBool::new(false),
            active_async_ops: Arc::new(AtomicUsize::new(0)),
            tick_wake: Arc::new(tokio::sync::Notify::new()),
            has_deferred: AtomicBool::new(false),
            deferred_replies: std::sync::Mutex::new(VecDeque::new()),
        }
    }

    #[cfg(target_os = "linux")]
    #[inline]
    pub(super) fn lookup_direct_udp(&self, id: u64) -> Option<Arc<sockets::DirectUdp>> {
        self.table
            .shard(id)
            .entries
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(&id)
            .filter(|entry| entry.module == "udp")
            .and_then(|entry| entry.payload.clone().downcast::<udp::UdpEntry>().ok())
            .map(|entry| Arc::clone(&entry.0))
    }

    #[cfg(target_os = "linux")]
    #[inline]
    pub(super) fn lookup_direct_ws(&self, id: u64, actor_id: u64) -> Option<Arc<ws::Session>> {
        self.table
            .shard(id)
            .entries
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(&id)
            .filter(|entry| {
                entry.module == "ws"
                    && entry
                        .owner
                        .as_ref()
                        .is_some_and(|o| o.actor_id == actor_id)
            })
            .and_then(|entry| entry.payload.clone().downcast::<ws::WsEntry>().ok())
            .map(|entry| Arc::clone(&entry.0))
    }

    #[cfg(target_os = "linux")]
    #[inline]
    pub(super) fn close_protocol_handle(&self, id: u64, module: &'static str, actor_id: u64) {
        self.table.close_if_owned(id, module, actor_id);
    }

    #[cfg(target_os = "linux")]
    #[inline]
    pub(super) fn wake_direct_protocol(&self, id: u64) -> bool {
        enum Target {
            Udp(Arc<sockets::DirectUdp>),
            Ws(Arc<ws::Session>),
        }
        let target = {
            let map = self
                .table
                .shard(id)
                .entries
                .read()
                .unwrap_or_else(|e| e.into_inner());
            map.get(&id).and_then(|entry| match entry.module {
                "udp" => entry
                    .payload
                    .clone()
                    .downcast::<udp::UdpEntry>()
                    .ok()
                    .map(|e| Target::Udp(Arc::clone(&e.0))),
                "ws" => entry
                    .payload
                    .clone()
                    .downcast::<ws::WsEntry>()
                    .ok()
                    .map(|e| Target::Ws(Arc::clone(&e.0))),
                _ => None,
            })
        };
        match target {
            Some(Target::Udp(u)) => u.wake_direct_reader(true, false),
            Some(Target::Ws(s)) => s.wake_direct_reader(true, false),
            None => false,
        }
    }

    #[cfg(target_os = "linux")]
    #[inline]
    pub(super) fn expire_direct_protocol(&self, id: u64, now: Instant) {
        enum Target {
            Udp(Arc<sockets::DirectUdp>),
            Ws(Arc<ws::Session>),
        }
        let target = {
            let map = self
                .table
                .shard(id)
                .entries
                .read()
                .unwrap_or_else(|e| e.into_inner());
            map.get(&id).and_then(|entry| match entry.module {
                "udp" => entry
                    .payload
                    .clone()
                    .downcast::<udp::UdpEntry>()
                    .ok()
                    .map(|e| Target::Udp(Arc::clone(&e.0))),
                "ws" => entry
                    .payload
                    .clone()
                    .downcast::<ws::WsEntry>()
                    .ok()
                    .map(|e| Target::Ws(Arc::clone(&e.0))),
                _ => None,
            })
        };
        match target {
            Some(Target::Udp(u)) => u.expire_direct_io(now),
            Some(Target::Ws(s)) => s.expire_direct_io(now),
            None => {}
        }
    }

    pub(super) fn observer_page(
        &self,
        after: Option<u64>,
        limit: usize,
    ) -> Option<Vec<ObserverResource>> {
        let mut items = Vec::new();
        for shard in &self.table.shards {
            let map = shard.entries.try_read().ok()?;
            for (&id, e) in map.iter() {
                if after.is_none_or(|cursor| id > cursor) {
                    items.push((
                        id,
                        ObserverResource::Port {
                            id,
                            owner: e.owner.as_ref().map(|o| o.actor_id),
                            protocol: e.module,
                            parent: e.parent,
                        },
                    ));
                }
            }
        }
        items.sort_unstable_by_key(|(id, _)| *id);
        items.truncate(limit);
        Some(items.into_iter().map(|(_, res)| res).collect())
    }

    #[inline]
    pub(super) fn len(&self) -> usize {
        self.table.len()
    }

    pub(super) fn retire(&self, actor: u64) {
        self.table.retire_actor(actor);
    }

    pub(super) fn sweep_expired_scoped(&self) {
        self.table.sweep_expired_scoped();
    }

    #[inline]
    pub(super) fn has_deferred(&self) -> bool {
        self.has_deferred.load(Ordering::Acquire)
    }

    pub(super) fn drain_deferred(&self, replies: &mut VecDeque<Completed>) {
        if !self.has_deferred.load(Ordering::Acquire) {
            return;
        }
        let mut guard = self
            .deferred_replies
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        replies.append(&mut *guard);
        self.has_deferred.store(false, Ordering::Release);
    }

    pub(super) fn shutdown(&self) {
        self.shutdown.send_replace(true);
        self.table.clear();
        let mut guard = self
            .deferred_replies
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard.clear();
        self.has_deferred.store(false, Ordering::Release);
    }

    pub(super) fn adopt(&self, source: u64, owner: SocketOwner) -> Context {
        let owner = Arc::new(owner);
        let ids: Vec<u64> = if source != 0 {
            let mut map = self
                .table
                .actor_shard(source)
                .handles
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            map.remove(&source)
                .map(|set| set.into_iter().collect())
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        let mut adopted = Vec::with_capacity(ids.len());
        for id in ids {
            let mut map = self
                .table
                .shard(id)
                .entries
                .write()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = map.get_mut(&id) {
                if entry.owner.as_ref().is_some_and(|o| o.actor_id == source) {
                    entry.owner = Some(owner.clone());
                    adopted.push(id);
                }
            }
        }
        if !adopted.is_empty() {
            if owner.actor_id != 0 {
                let mut map = self
                    .table
                    .actor_shard(owner.actor_id)
                    .handles
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                map.entry(owner.actor_id)
                    .or_default()
                    .extend(adopted.iter().copied());
            }
            if owner.scope.is_some() {
                let mut scoped = self.table.scoped.lock().unwrap_or_else(|e| e.into_inner());
                scoped.extend(adopted.iter().copied());
                self.table.has_scoped.store(true, Ordering::Release);
            }
        }
        // Reuse the publication guard so cancellation closes adopted resources.
        Context {
            table: self.table.clone(),
            module: "",
            owner: Some(owner),
            parent: None,
            slots: self.slots.clone(),
            direct_poller: Some(Arc::clone(&self.direct_poller)),
            tick: Some(self.tick.clone()),
            bytes: 0,
            created: adopted,
            owner_only: false,
        }
    }

    pub(super) fn publish_completed(&self, completed: Completed) {
        let shared = Arc::clone(&completed._permit.shared);
        if let Some(deferred) = completed.try_publish(&shared) {
            let mut guard = self
                .deferred_replies
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            guard.push_back(deferred);
            self.has_deferred.store(true, Ordering::Release);
            drop(guard);
            let _ = shared.shards[0].waker.wake();
        }
    }

    pub(super) fn enter_active_op(&self, runtime: &tokio::runtime::Handle) -> ActiveOpGuard {
        if !self.tick_started.load(Ordering::Acquire)
            && !self.tick_started.swap(true, Ordering::AcqRel)
        {
            let mut shutdown_rx = self.shutdown.subscribe();
            let tick_tx = self.tick.clone();
            let active = Arc::clone(&self.active_async_ops);
            let wake = Arc::clone(&self.tick_wake);
            runtime.spawn(async move {
                let mut seq = 0u64;
                loop {
                    if active.load(Ordering::Acquire) == 0 {
                        tokio::select! {
                            biased;
                            _ = shutdown_rx.wait_for(|s| *s) => break,
                            _ = wake.notified() => {}
                        }
                        continue;
                    }
                    tokio::select! {
                        biased;
                        _ = shutdown_rx.wait_for(|s| *s) => break,
                        _ = tokio::time::sleep(Duration::from_millis(50)) => {
                            seq = seq.wrapping_add(1);
                            tick_tx.send_replace(seq);
                        }
                    }
                }
            });
        }
        let prev = self.active_async_ops.fetch_add(1, Ordering::AcqRel);
        if prev == 0 {
            self.tick_wake.notify_one();
        }
        ActiveOpGuard {
            active: Arc::clone(&self.active_async_ops),
        }
    }

    pub(super) fn finish_job(&self, job: Job, result: Result<Value, String>, context: Option<Context>) {
        let success = result.is_ok();
        if let Some(mut reply) = complete(job, result) {
            if success {
                reply.protocol = context;
            }
            self.publish_completed(reply);
        }
    }

    /// Zero-suspend synchronous fast path called directly from a Cel worker
    /// before allocating a `WaitRegistry` ticket or spawning on Tokio.
    pub(super) fn try_run_inline(
        &self,
        callee: &str,
        args: &[Value],
        owner: SocketOwner,
        max_bytes: usize,
    ) -> Option<Result<Value, String>> {
        let (module, op) = callee.strip_prefix("std::")?.split_once("::")?;
        let module = match module {
            "ws" => "ws",
            "udp" => "udp",
            "port" => "port",
            "http2" => "http2",
            "http3" => "http3",
            _ => return None,
        };
        if matches!(
            (module, op),
            ("http2" | "http3", "request" | "connect" | "listen" | "accept")
        ) {
            return None;
        }
        let owner_only = matches!(
            (module, op),
            ("ws", "recv" | "send") | (_, "read_request" | "respond")
        );
        let mut cx = Context {
            table: self.table.clone(),
            module,
            owner: Some(Arc::new(owner)),
            parent: if op == "accept_request" {
                match args.first() {
                    Some(Value::U64(h)) => Some(*h),
                    _ => None,
                }
            } else {
                None
            },
            slots: self.slots.clone(),
            direct_poller: Some(Arc::clone(&self.direct_poller)),
            tick: Some(self.tick.clone()),
            bytes: max_bytes,
            created: vec![],
            owner_only,
        };
        let result = if op == "close" {
            Some(match args {
                [Value::U64(id)] => cx.close(*id).map(Value::Bool),
                _ => Err("close requires a handle".into()),
            })
        } else if cfg!(target_os = "linux") && module == "udp" {
            udp::try_run_sync(&mut cx, op, args)
        } else {
            let shard_key = match args.first() { Some(Value::U64(id)) => *id, _ => 0 };
            let Ok(runtime) = shared_protocol_handle(self.workers, shard_key) else { return None; }; let _guard = runtime.enter();
            match module {
                "udp" => udp::try_run_sync(&mut cx, op, args),
                "http2" => http2::try_run_sync(&mut cx, op, args),
                "http3" => http3::try_run_sync(&mut cx, op, args),
                "ws" => ws::try_run_sync(&mut cx, op, args),
                _ => None,
            }
        }?;
        if result.is_ok() {
            cx.publish();
        }
        Some(result)
    }

    pub(super) fn submit(self: &Arc<Self>, mut job: Job) {
        let shared = Arc::clone(&job.permit.shared);
        if !live(&shared, &job.effect) {
            job.effect.cancel_wait();
            return;
        }
        if !job.unbounded_accept && job.deadline <= Instant::now() {
            if job.effect.submission_started() || job.effect.begin_submission() {
                self.finish_job(job, Err("operation timed out".into()), None);
            }
            return;
        }
        if !job.effect.begin_submission() {
            return;
        }
        let (module, op) = job
            .effect
            .request()
            .callee
            .strip_prefix("std::")
            .unwrap()
            .split_once("::")
            .unwrap();
        let module = match module {
            "ws" => "ws",
            "udp" => "udp",
            "port" => "port",
            "http2" => "http2",
            "http3" => "http3",
            _ => unreachable!(),
        };
        let op = op.to_owned();
        let args = job.effect.take_arguments();
        let owner_only = matches!(
            (module, op.as_str()),
            ("ws", "recv" | "send") | (_, "read_request" | "respond")
        );
        let owner = Arc::new(SocketOwner::for_effect(
            &job.effect,
            job.effect.socket_owner(),
        ));
        let mut cx = Context {
            table: self.table.clone(),
            module,
            owner: Some(owner.clone()),
            parent: if op == "accept_request" {
                match args.first() {
                    Some(Value::U64(h)) => Some(*h),
                    _ => None,
                }
            } else {
                None
            },
            slots: self.slots.clone(),
            direct_poller: Some(Arc::clone(&self.direct_poller)),
            tick: Some(self.tick.clone()),
            bytes: shared.config.max_bytes,
            created: vec![],
            owner_only,
        };

        // Synchronous O(1) fast paths executed directly on the calling Cel worker
        // (zero Tokio spawn, zero cross-thread hop).
        if op == "close" {
            let result = match args.as_slice() {
                [Value::U64(id)] => cx.close(*id).map(Value::Bool),
                _ => Err("close requires a handle".into()),
            };
            self.finish_job(job, result, Some(cx));
            return;
        }
        let sync_result = if matches!(
            (module, op.as_str()),
            ("http2" | "http3", "request" | "connect" | "listen" | "accept")
        ) {
            None
        } else {
            let shard_key = match args.first() { Some(Value::U64(id)) => *id, _ => 0 };
            let _guard = shared_protocol_handle(self.workers, shard_key).ok().map(|rt| rt.enter());
            match module {
                "udp" => udp::try_run_sync(&mut cx, &op, &args),
                "http2" => http2::try_run_sync(&mut cx, &op, &args),
                "http3" => http3::try_run_sync(&mut cx, &op, &args),
                "ws" => ws::try_run_sync(&mut cx, &op, &args),
                _ => None,
            }
        };
        if let Some(result) = sync_result {
            self.finish_job(job, result, Some(cx));
            return;
        }

        let shard_key = match args.first() {
            Some(Value::U64(id)) => *id,
            _ => 0,
        };
        let runtime = match shared_protocol_handle(self.workers, shard_key) {
            Ok(runtime) => runtime,
            Err(e) => {
                self.finish_job(job, Err(e), None);
                return;
            }
        };

        // Zero-spawn direct waiter paths for HTTP/2 and HTTP/3 server ops:
        // park directly inside the connection driver without spawning a Tokio task.
        if module == "http2" && op == "accept_request" {
            let active_guard = self.enter_active_op(runtime);
            match http2::try_park_accept(
                cx,
                &args,
                Arc::clone(self),
                Arc::clone(&shared),
                job,
                active_guard,
            ) {
                Ok(()) => return,
                Err((returned_cx, returned_job)) => {
                    cx = returned_cx;
                    job = returned_job;
                }
            }
        }
        if module == "http2" && op == "read_request" {
            let _guard = runtime.enter();
            let active_guard = self.enter_active_op(runtime);
            match http2::try_park_read_request(
                cx,
                &args,
                Arc::clone(self),
                Arc::clone(&shared),
                job,
                active_guard,
            ) {
                Ok(()) => return,
                Err((returned_cx, returned_job)) => {
                    cx = returned_cx;
                    job = returned_job;
                }
            }
        }
        if module == "http3" && op == "accept_request" {
            let active_guard = self.enter_active_op(runtime);
            match http3::try_park_accept(
                cx,
                &args,
                Arc::clone(self),
                Arc::clone(&shared),
                job,
                active_guard,
            ) {
                Ok(()) => return,
                Err((returned_cx, returned_job)) => {
                    cx = returned_cx;
                    job = returned_job;
                }
            }
        }

        // Zero-spawn direct multiplexing for HTTP/2 and HTTP/3 client requests:
        // starts eagerly on the calling thread and parks inside the Client driver.
        let mut started_h2_req = None;
        let mut args = args;
        if module == "http3" && op == "request" {
            let _guard = runtime.enter();
            let active_guard = self.enter_active_op(runtime);
            match http3::try_park_request(
                cx,
                args,
                Arc::clone(self),
                Arc::clone(&shared),
                job,
                active_guard,
            ) {
                Ok(()) => return,
                Err((returned_cx, returned_args, returned_job)) => {
                    cx = returned_cx;
                    args = returned_args;
                    job = returned_job;
                }
            }
        }
        if module == "http2" && op == "request" {
            let _guard = runtime.enter();
            let active_guard = self.enter_active_op(runtime);
            match http2::try_park_request(
                cx,
                args,
                Arc::clone(self),
                Arc::clone(&shared),
                job,
                active_guard,
            ) {
                Ok(()) => return,
                Err((returned_cx, returned_args, returned_job)) => {
                    cx = returned_cx;
                    job = returned_job;
                    match http2::try_start_request(&cx, returned_args) {
                        http2::StartRequestOutcome::Started(started) => {
                            started_h2_req = Some(started);
                            args = Vec::new();
                        }
                        http2::StartRequestOutcome::Finished(result) => {
                            self.finish_job(job, result, Some(cx));
                            return;
                        }
                        http2::StartRequestOutcome::Defer(deferred_args) => {
                            args = deferred_args;
                        }
                    }
                }
            }
        }

        let (watched, cancel_handle) = match args.first() {
            Some(Value::U64(id)) => self
                .table
                .shard(*id)
                .entries
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .get(id)
                .filter(|entry| entry.module == module && (!owner_only || cx.owns(entry)))
                .map_or((None, None), |entry| {
                    (
                        Some(entry.closed.clone()),
                        owner_only.then_some((*id, module, owner.actor_id)),
                    )
                }),
            _ => match started_h2_req.as_ref().map(|s| s.client_id) {
                Some(id) => self
                    .table
                    .shard(id)
                    .entries
                    .read()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(&id)
                    .filter(|entry| entry.module == module)
                    .map_or((None, None), |entry| (Some(entry.closed.clone()), None)),
                None => (None, None),
            },
        };
        let port_policy = if module == "port" {
            Some(port::PortPolicy {
                allowed_ports: shared.config.allowed_ports.clone(),
                max_ports: shared.config.max_ports,
                active_ports: self.active_ports.clone(),
            })
        } else {
            None
        };
        let hub = Arc::clone(self);
        let mut shutdown_rx = self.shutdown.subscribe();
        let mut tick_rx = self.tick.subscribe();
        let active_guard = self.enter_active_op(runtime);
        let deadline = job.deadline;
        let unbounded_accept = job.unbounded_accept;

        runtime.spawn(async move {
            let _active_guard = active_guard;
            enum Outcome {
                Done(Result<Value, String>),
                HandleClosed,
                CancelledOrTimedOut,
            }

            let handle_closed = async {
                if let Some(sender) = watched {
                    let mut signal = sender.subscribe();
                    let _ = signal.wait_for(|closed| *closed).await;
                } else {
                    std::future::pending::<()>().await;
                }
            };
            let hub_shutdown = async {
                let _ = shutdown_rx.wait_for(|stopped| *stopped).await;
            };
            let timer_or_cancelled = async {
                let cancel_poll = Duration::from_millis(50);
                loop {
                    let now = Instant::now();
                    if !unbounded_accept && now >= deadline {
                        break;
                    }
                    if !unbounded_accept {
                        let rem = deadline.saturating_duration_since(now);
                        if rem < cancel_poll {
                            tokio::time::sleep(rem).await;
                            if !live(&shared, &job.effect) || Instant::now() >= deadline {
                                break;
                            }
                            continue;
                        }
                    }
                    if tick_rx.changed().await.is_err() {
                        break;
                    }
                    if !live(&shared, &job.effect) {
                        break;
                    }
                }
            };
            let operation = async {
                if let Some(started) = started_h2_req {
                    return started.finish().await;
                }
                match module {
                    "udp" => udp::run(&mut cx, &op, args).await,
                    "port" => port::run(&mut cx, port_policy.as_ref().unwrap(), &op, args).await,
                    "ws" => ws::run(&mut cx, &op, args).await,
                    "http2" => http2::run(&mut cx, &op, args).await,
                    _ => http3::run(&mut cx, &op, args).await,
                }
            };

            let outcome = tokio::select! {
                biased;
                _ = hub_shutdown => Outcome::CancelledOrTimedOut,
                _ = handle_closed => Outcome::HandleClosed,
                _ = timer_or_cancelled => Outcome::CancelledOrTimedOut,
                result = operation => Outcome::Done(result),
            };

            match outcome {
                Outcome::Done(result) => {
                    hub.finish_job(job, result, Some(cx));
                }
                Outcome::HandleClosed => {
                    drop(cx);
                    hub.finish_job(job, Err("protocol handle was closed".into()), None);
                }
                Outcome::CancelledOrTimedOut => {
                    drop(cx);
                    if let Some((id, module, actor)) = cancel_handle {
                        hub.table.close_if_owned(id, module, actor);
                    }
                    hub.finish_job(
                        job,
                        Err("protocol operation cancelled or timed out".into()),
                        None,
                    );
                }
            }
        });
    }
}

/// Process-wide sharded single-threaded (`current_thread`) Tokio runtime pool for
/// protocol I/O drivers (HTTP/2, HTTP/3, WebSocket, UDP).
/// Each shard runs on a dedicated OS thread with zero work-stealing or cross-worker
/// task migration, keeping each connection driver pinned to one thread identically on
/// Linux and Windows.
fn shared_protocol_handle(
    workers: usize,
    shard_key: u64,
) -> Result<&'static tokio::runtime::Handle, String> {
    static SHARDS: std::sync::OnceLock<Result<Vec<tokio::runtime::Handle>, String>> =
        std::sync::OnceLock::new();
    let count = workers.max(1);
    let handles = match SHARDS.get_or_init(|| {
        let mut out = Vec::with_capacity(count);
        for idx in 0..count {
            let (tx, rx) = std::sync::mpsc::sync_channel::<Result<tokio::runtime::Handle, String>>(1);
            std::thread::Builder::new()
                .name(format!("cel-proto-{idx}"))
                .spawn(move || {
                    match tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                    {
                        Ok(rt) => {
                            let handle = rt.handle().clone();
                            let _ = tx.send(Ok(handle));
                            rt.block_on(std::future::pending::<()>());
                        }
                        Err(err) => {
                            let _ = tx.send(Err(err.to_string()));
                        }
                    }
                })
                .map_err(|e| e.to_string())?;
            let handle = rx
                .recv()
                .map_err(|_| "protocol runtime thread exited during startup".to_owned())??;
            out.push(handle);
        }
        Ok(out)
    }) {
        Ok(handles) => handles,
        Err(e) => return Err(e.clone()),
    };
    let idx = (shard_key as usize) % handles.len();
    Ok(&handles[idx])
}

pub(super) fn admission(effect: &Effect, config: &Config) -> Result<usize, Fault> {
    let req = effect.request();
    admission_parts(&req.callee, &req.arguments, req.result_shape.as_deref(), config)
}

pub(super) fn admission_parts(
    callee: &str,
    arguments: &[Value],
    result_shape: Option<&ValueShape>,
    config: &Config,
) -> Result<usize, Fault> {
    let (params, out) = builtins::protocol_signature(callee)
        .ok_or_else(|| invalid("unknown protocol operation"))?;
    let binaries = || ValueShape::Vector(Box::new(ValueShape::Binary));
    let shape = match out {
        "u64" => ValueShape::U64,
        "String" => ValueShape::HeapText,
        "bool" => ValueShape::Bool,
        "Binary" => ValueShape::Binary,
        "Vec<Binary>" => binaries(),
        "{String,u64}" => ValueShape::tuple([ValueShape::HeapText, ValueShape::U64]),
        "{String,u64,Binary}" => {
            ValueShape::tuple([ValueShape::HeapText, ValueShape::U64, ValueShape::Binary])
        }
        _ => return Err(invalid("protocol result type")),
    };
    if result_shape
        != Some(&ValueShape::Result(
            Box::new(shape),
            Box::new(ValueShape::HeapText),
        ))
        || params.len() != arguments.len()
    {
        return Err(invalid("protocol signature mismatch"));
    }
    let mut size = 128;
    for ((field, kind), v) in params.iter().zip(arguments) {
        size += match (*kind, v) {
            ("u64", Value::U64(_)) => 8,
            ("String", Value::Text(text))
                if text.len()
                    <= if matches!(*field, "certificate" | "key" | "ca") {
                        1024 * 1024
                    } else {
                        65536
                    } =>
            {
                text.len()
            }
            ("Binary", Value::Bytes(b)) if b.len() <= config.max_bytes => b.len(),
            ("Vec<String>", Value::Vector { elements, .. }) if elements.len() <= 32 => {
                let mut total = 0;
                for v in elements {
                    let Value::Text(s) = v else {
                        return Err(invalid("expected protocol name"));
                    };
                    if s.len() > 4096 {
                        return Err(invalid("protocol/port string argument exceeds 4096 bytes"));
                    }
                    total += s.len();
                }
                total
            }
            ("Vec<Binary>", Value::Vector { elements, .. }) if elements.len() <= 1024 => {
                let mut total = 0;
                for v in elements {
                    let Value::Bytes(b) = v else {
                        return Err(invalid("header must be binary"));
                    };
                    total += b.len();
                    if total > 256 * 1024 {
                        return Err(invalid("headers exceed 256KiB"));
                    }
                }
                total
            }
            _ => return Err(invalid("protocol argument type or size limit")),
        };
    }
    if matches!(out, "Binary" | "Vec<Binary>" | "{String,u64,Binary}") {
        size += config.max_bytes + 16384;
    }
    Ok(size)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protocol_table_sharded_distribution_and_clear_semantics() {
        let table = Arc::new(ProtocolTable::for_workers(8));
        assert!(table.shards.len().is_power_of_two());
        assert_eq!(table.len(), 0);
        let slots = sockets::SocketSlots::new(128);

        let mut parent_ctx = Context {
            table: Arc::clone(&table),
            module: "http2",
            owner: None,
            parent: None,
            slots: slots.clone(),
            direct_poller: None,
            tick: None,
            bytes: 4096,
            created: vec![],
            owner_only: false,
        };
        let Value::U64(parent_id) = parent_ctx.insert(0u64).unwrap() else {
            panic!("parent handle");
        };
        let mut unrelated_ids = Vec::new();
        for i in 0..4u64 {
            let Value::U64(uid) = parent_ctx.insert(1000 + i).unwrap() else {
                panic!("unrelated handle");
            };
            unrelated_ids.push(uid);
        }
        parent_ctx.publish();

        // Register 32 child streams under parent_id spread across multiple shards.
        let mut child_ctx = Context {
            table: Arc::clone(&table),
            module: "http2",
            owner: None,
            parent: Some(parent_id),
            slots: slots.clone(),
            direct_poller: None,
            tick: None,
            bytes: 4096,
            created: vec![],
            owner_only: false,
        };
        let mut child_ids = Vec::new();
        let mut child_shards = std::collections::HashSet::new();
        for i in 0..32u64 {
            let Value::U64(cid) = child_ctx.insert(i).unwrap() else {
                panic!("child handle");
            };
            child_shards.insert(table.shard(cid) as *const ProtocolShard as usize);
            child_ids.push(cid);
        }
        child_ctx.publish();
        assert!(
            child_shards.len() >= 2,
            "child streams should span multiple shards"
        );
        assert_eq!(table.len(), 1 + unrelated_ids.len() + child_ids.len());

        // Closing half the children removes them from parent's child set (zero memory leak).
        for &cid in &child_ids[..16] {
            assert_eq!(child_ctx.close(cid).unwrap(), true);
        }
        {
            let map = table.shard(parent_id).entries.read().unwrap();
            let active = map
                .get(&parent_id)
                .unwrap()
                .children
                .get()
                .unwrap()
                .lock()
                .unwrap()
                .len();
            assert_eq!(active, 16, "closed child streams must be removed from parent");
        }

        // Closing parent removes parent + remaining 16 active children, leaving unrelated handles intact.
        assert_eq!(parent_ctx.close(parent_id).unwrap(), true);
        assert!(!table.contains_key(parent_id));
        for &cid in &child_ids {
            assert!(
                !table.contains_key(cid),
                "child stream {cid} should be closed with parent"
            );
        }
        for &uid in &unrelated_ids {
            assert!(
                table.contains_key(uid),
                "unrelated handle {uid} must remain open"
            );
        }
        assert_eq!(table.len(), unrelated_ids.len());
        // Closing an already-closed parent is a no-op returning false.
        assert_eq!(parent_ctx.close(parent_id).unwrap(), false);

        table.clear();
        assert_eq!(table.len(), 0);
    }

    #[test]
    fn protocol_table_no_children_leak_over_10k_streams() {
        let table = Arc::new(ProtocolTable::for_workers(8));
        let slots = sockets::SocketSlots::unbounded();
        let mut parent_ctx = Context {
            table: Arc::clone(&table),
            module: "http2",
            owner: None,
            parent: None,
            slots: slots.clone(),
            direct_poller: None,
            tick: None,
            bytes: 4096,
            created: vec![],
            owner_only: false,
        };
        let Value::U64(parent_id) = parent_ctx.insert(0u64).unwrap() else {
            panic!("parent handle");
        };
        parent_ctx.publish();

        for i in 0..10_000u64 {
            let mut child_ctx = Context {
                table: Arc::clone(&table),
                module: "http2",
                owner: None,
                parent: Some(parent_id),
                slots: slots.clone(),
                direct_poller: None,
                tick: None,
                bytes: 4096,
                created: vec![],
                owner_only: false,
            };
            let Value::U64(cid) = child_ctx.insert(i).unwrap() else {
                panic!("child handle");
            };
            child_ctx.publish();
            assert!(child_ctx.close(cid).unwrap());
        }
        assert_eq!(table.len(), 1);
        let active_children = table
            .shard(parent_id)
            .entries
            .read()
            .unwrap()
            .get(&parent_id)
            .unwrap()
            .children
            .get()
            .unwrap()
            .lock()
            .unwrap()
            .len();
        assert_eq!(
            active_children, 0,
            "parent child set must stay empty after 10k closed streams"
        );
        assert!(parent_ctx.close(parent_id).unwrap());
        assert_eq!(table.len(), 0);
    }
}
