use super::*;
use std::any::Any;
use std::collections::HashSet;
use std::sync::OnceLock;

mod fs_watch;
mod http2;
mod http3;
mod http_fields;
mod port;
mod udp;
mod ws;
pub(crate) type DirectWsSession = ws::Session;

type FastU64Set = HashSet<u64, std::hash::BuildHasherDefault<FastU64Hasher>>;
type FastU64Map<V> = HashMap<u64, V, std::hash::BuildHasherDefault<FastU64Hasher>>;
type ChildSet = Arc<std::sync::Mutex<FastU64Set>>;

const PROTO_CHUNK_SHIFT: usize = 8;
const PROTO_CHUNK_SIZE: usize = 1 << PROTO_CHUNK_SHIFT; // 256 slots per lazy chunk
const PROTO_CHUNK_MASK: usize = PROTO_CHUNK_SIZE - 1;
const PROTO_GEN_MASK: u32 = 0xFF_FFFF; // 24-bit non-zero generation in bits [61:38]
const PROTO_SLOT_MASK: u64 = 0x3FFF_FFFF; // 30-bit local slot index in bits [37:8]

struct ProtocolSlabSlot {
    id: u64,
    gen: u32,
    reserved: bool,
    next_free: u32,
    entry: Option<Entry>,
}

#[derive(Default)]
struct ProtocolSlab {
    chunks: Vec<Box<[ProtocolSlabSlot; PROTO_CHUNK_SIZE]>>,
    free_head: Option<u32>,
    len: usize,
}

impl ProtocolSlab {
    #[inline]
    fn decode(id: u64) -> Option<(usize, u32)> {
        if (id & (1u64 << 63)) == 0 || (id & TRANSIENT_BIT) != 0 {
            return None;
        }
        let slot = ((id >> 8) & PROTO_SLOT_MASK) as usize;
        let gen = ((id >> 38) as u32) & PROTO_GEN_MASK;
        if gen == 0 {
            return None;
        }
        Some((slot, gen))
    }

    fn alloc_chunk(&mut self) {
        let base = (self.chunks.len() * PROTO_CHUNK_SIZE) as u32;
        let prev_head = self.free_head;
        let chunk_vec: Vec<ProtocolSlabSlot> = (0..PROTO_CHUNK_SIZE)
            .map(|i| {
                let idx = base + (i as u32);
                let next_free = if i + 1 < PROTO_CHUNK_SIZE {
                    idx + 1
                } else {
                    prev_head.unwrap_or(u32::MAX)
                };
                ProtocolSlabSlot {
                    id: 0,
                    gen: 0,
                    reserved: false,
                    next_free,
                    entry: None,
                }
            })
            .collect();
        let boxed: Box<[ProtocolSlabSlot; PROTO_CHUNK_SIZE]> = chunk_vec
            .into_boxed_slice()
            .try_into()
            .ok()
            .expect("protocol slab chunk size");
        self.chunks.push(boxed);
        self.free_head = Some(base);
    }

    fn reserve_id(&mut self, shard_idx: usize) -> u64 {
        if self.free_head.is_none() {
            self.alloc_chunk();
        }
        let local_slot = self.free_head.take().expect("free slot");
        let slot_usize = local_slot as usize;
        let slot = &mut self.chunks[slot_usize >> PROTO_CHUNK_SHIFT][slot_usize & PROTO_CHUNK_MASK];
        self.free_head = (slot.next_free != u32::MAX).then_some(slot.next_free);
        let mut next_gen = slot.gen.wrapping_add(1) & PROTO_GEN_MASK;
        if next_gen == 0 {
            next_gen = 1;
        }
        slot.gen = next_gen;
        slot.reserved = true;
        slot.entry = None;
        let id = (1u64 << 63)
            | ((next_gen as u64) << 38)
            | ((local_slot as u64) << 8)
            | ((shard_idx as u64) & 0xFF);
        slot.id = id;
        id
    }

    fn cancel_reserved(&mut self, id: u64) {
        let Some((local_slot, gen)) = Self::decode(id) else {
            return;
        };
        let Some(chunk) = self.chunks.get_mut(local_slot >> PROTO_CHUNK_SHIFT) else {
            return;
        };
        let slot = &mut chunk[local_slot & PROTO_CHUNK_MASK];
        if slot.gen == gen && slot.reserved && slot.entry.is_none() {
            slot.reserved = false;
            slot.id = 0;
            slot.next_free = self.free_head.unwrap_or(u32::MAX);
            self.free_head = Some(local_slot as u32);
        }
    }

    fn insert(&mut self, id: u64, entry: Entry) {
        let (local_slot, gen) = Self::decode(id).expect("valid reserved protocol slab id");
        let slot = &mut self.chunks[local_slot >> PROTO_CHUNK_SHIFT][local_slot & PROTO_CHUNK_MASK];
        debug_assert!(slot.gen == gen && slot.reserved && slot.entry.is_none());
        slot.reserved = false;
        slot.id = id;
        if slot.entry.replace(entry).is_none() {
            self.len += 1;
        }
    }

    #[inline]
    fn get(&self, id: &u64) -> Option<&Entry> {
        let (local_slot, gen) = Self::decode(*id)?;
        let chunk = self.chunks.get(local_slot >> PROTO_CHUNK_SHIFT)?;
        let slot = &chunk[local_slot & PROTO_CHUNK_MASK];
        if slot.gen == gen && slot.id == *id {
            slot.entry.as_ref()
        } else {
            None
        }
    }

    #[inline]
    fn get_mut(&mut self, id: &u64) -> Option<&mut Entry> {
        let (local_slot, gen) = Self::decode(*id)?;
        let chunk = self.chunks.get_mut(local_slot >> PROTO_CHUNK_SHIFT)?;
        let slot = &mut chunk[local_slot & PROTO_CHUNK_MASK];
        if slot.gen == gen && slot.id == *id {
            slot.entry.as_mut()
        } else {
            None
        }
    }

    #[inline]
    fn contains_key(&self, id: &u64) -> bool {
        self.get(id).is_some()
    }

    fn remove(&mut self, id: &u64) -> Option<Entry> {
        let (local_slot, gen) = Self::decode(*id)?;
        let chunk = self.chunks.get_mut(local_slot >> PROTO_CHUNK_SHIFT)?;
        let slot = &mut chunk[local_slot & PROTO_CHUNK_MASK];
        if slot.gen != gen || slot.id != *id {
            return None;
        }
        let removed = slot.entry.take()?;
        self.len -= 1;
        slot.id = 0;
        slot.reserved = false;
        slot.next_free = self.free_head.unwrap_or(u32::MAX);
        self.free_head = Some(local_slot as u32);
        Some(removed)
    }

    #[inline]
    fn len(&self) -> usize {
        self.len
    }

    fn iter(&self) -> impl Iterator<Item = (&u64, &Entry)> {
        self.chunks.iter().flat_map(|chunk| {
            chunk
                .iter()
                .filter_map(|slot| slot.entry.as_ref().map(|e| (&slot.id, e)))
        })
    }

    fn drain(&mut self) -> Vec<(u64, Entry)> {
        let mut out = Vec::with_capacity(self.len);
        for (c_idx, chunk) in self.chunks.iter_mut().enumerate() {
            let base = (c_idx * PROTO_CHUNK_SIZE) as u32;
            for (s_idx, slot) in chunk.iter_mut().enumerate() {
                if let Some(entry) = slot.entry.take() {
                    let id = slot.id;
                    slot.id = 0;
                    slot.reserved = false;
                    let local_slot = base + (s_idx as u32);
                    slot.next_free = self.free_head.unwrap_or(u32::MAX);
                    self.free_head = Some(local_slot);
                    out.push((id, entry));
                }
            }
        }
        self.len = 0;
        out
    }
}

#[repr(align(64))]
struct ProtocolShard {
    entries: std::sync::RwLock<ProtocolSlab>,
}

const TRANSIENT_BIT: u64 = 1u64 << 62;
const TRANSIENT_SLOTS: usize = 64;
const TRANSIENT_MASK: usize = TRANSIENT_SLOTS - 1;
const TRANSIENT_SEQ_MASK: u64 = (1u64 << 54) - 1;

struct TransientEntry {
    id: u64,
    _slot: sockets::SocketSlot,
    module: &'static str,
    actor_id: u64,
    parent_id: u64,
    proto_shard: usize,
    payload: Payload,
}

#[repr(align(64))]
struct TransientSlot {
    entry: std::sync::Mutex<Option<TransientEntry>>,
}

#[repr(align(64))]
struct ActorShard {
    handles: std::sync::Mutex<FastU64Map<FastU64Set>>,
}

struct ProtocolTable {
    shards: Box<[ProtocolShard]>,
    actor_shards: Box<[ActorShard]>,
    transient_slots: Box<[TransientSlot]>,
    transient_active: AtomicUsize,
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
                entries: std::sync::RwLock::new(ProtocolSlab::default()),
            })
            .collect::<Vec<_>>()
            .into_boxed_slice();
        let actor_shards = (0..count)
            .map(|_| ActorShard {
                handles: std::sync::Mutex::new(HashMap::default()),
            })
            .collect::<Vec<_>>()
            .into_boxed_slice();
        let transient_slots = (0..TRANSIENT_SLOTS)
            .map(|_| TransientSlot {
                entry: std::sync::Mutex::new(None),
            })
            .collect::<Vec<_>>()
            .into_boxed_slice();
        Self {
            shards,
            actor_shards,
            transient_slots,
            transient_active: AtomicUsize::new(0),
            shard_mask: count - 1,
            count: AtomicUsize::new(0),
            next_id: AtomicU64::new(1),
            has_scoped: AtomicBool::new(false),
            scoped: std::sync::Mutex::new(HashSet::default()),
        }
    }

    #[inline]
    fn is_transient_id(id: u64) -> bool {
        (id & TRANSIENT_BIT) != 0
    }

    #[inline]
    fn transient_slot_for_actor(actor_id: u64) -> usize {
        let h = actor_id.wrapping_mul(0x9e37_79b9_7f4a_7c15);
        ((h ^ (h >> 32)) as usize) & TRANSIENT_MASK
    }

    #[inline]
    fn transient_slot_for_id(id: u64) -> usize {
        ((id >> 54) as usize) & TRANSIENT_MASK
    }

    #[inline]
    fn alloc_transient_id(&self, slot_idx: usize) -> u64 {
        let seq = self.next_id.fetch_add(1, Ordering::Relaxed) & TRANSIENT_SEQ_MASK;
        (1u64 << 63) | TRANSIENT_BIT | ((slot_idx as u64) << 54) | seq
    }

    #[inline]
    fn shard(&self, id: u64) -> &ProtocolShard {
        &self.shards[(id as usize) & self.shard_mask]
    }

    #[inline]
    fn actor_shard(&self, actor_id: u64) -> &ActorShard {
        let h = actor_id.wrapping_mul(0x9e37_79b9_7f4a_7c15);
        &self.actor_shards[((h ^ (h >> 32)) as usize) & self.shard_mask]
    }

    #[inline]
    fn alloc_id(&self) -> u64 {
        let shard_idx = (self.next_id.fetch_add(1, Ordering::Relaxed) as usize) & self.shard_mask;
        self.shards[shard_idx]
            .entries
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .reserve_id(shard_idx)
    }

    #[cfg(test)]
    fn contains_key(&self, id: u64) -> bool {
        if Self::is_transient_id(id) {
            let slot = &self.transient_slots[Self::transient_slot_for_id(id)];
            return slot
                .entry
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_ref()
                .is_some_and(|e| e.id == id);
        }
        self.shard(id)
            .entries
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(&id)
    }

    fn len(&self) -> usize {
        self.count.load(Ordering::Acquire)
    }

    #[inline]
    fn proto_shard_for(&self, id: u64) -> Option<usize> {
        if Self::is_transient_id(id) {
            let slot = &self.transient_slots[Self::transient_slot_for_id(id)];
            return slot
                .entry
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_ref()
                .filter(|e| e.id == id)
                .map(|e| e.proto_shard);
        }
        self.shard(id)
            .entries
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(&id)
            .map(|e| e.proto_shard)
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
        if let Some(tx) = removed.closed.get() {
            tx.send_replace(true);
        }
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
        if matches!(removed.module, "http2" | "http3")
            && self.transient_active.load(Ordering::Acquire) > 0
        {
            for slot in &self.transient_slots {
                let taken = {
                    let mut guard = slot.entry.lock().unwrap_or_else(|e| e.into_inner());
                    if guard.as_ref().is_some_and(|e| e.parent_id == id) {
                        self.count.fetch_sub(1, Ordering::Relaxed);
                        self.transient_active.fetch_sub(1, Ordering::AcqRel);
                        guard.take()
                    } else {
                        None
                    }
                };
                drop(taken);
            }
        }
    }

    fn remove_entry(&self, id: u64) -> bool {
        if Self::is_transient_id(id) {
            let slot = &self.transient_slots[Self::transient_slot_for_id(id)];
            let taken = {
                let mut guard = slot.entry.lock().unwrap_or_else(|e| e.into_inner());
                if guard.as_ref().is_some_and(|e| e.id == id) {
                    self.count.fetch_sub(1, Ordering::Relaxed);
                    self.transient_active.fetch_sub(1, Ordering::AcqRel);
                    guard.take()
                } else {
                    None
                }
            };
            return taken.is_some();
        }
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
        if Self::is_transient_id(id) {
            let slot = &self.transient_slots[Self::transient_slot_for_id(id)];
            let taken = {
                let mut guard = slot.entry.lock().unwrap_or_else(|e| e.into_inner());
                if guard
                    .as_ref()
                    .is_some_and(|e| e.id == id && e.module == module && e.actor_id == actor_id)
                {
                    self.count.fetch_sub(1, Ordering::Relaxed);
                    self.transient_active.fetch_sub(1, Ordering::AcqRel);
                    guard.take()
                } else {
                    None
                }
            };
            drop(taken);
            return;
        }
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
        if self.transient_active.load(Ordering::Acquire) > 0 {
            let slot = &self.transient_slots[Self::transient_slot_for_actor(actor_id)];
            let taken = {
                let mut guard = slot.entry.lock().unwrap_or_else(|e| e.into_inner());
                if guard.as_ref().is_some_and(|e| e.actor_id == actor_id) {
                    self.count.fetch_sub(1, Ordering::Relaxed);
                    self.transient_active.fetch_sub(1, Ordering::AcqRel);
                    guard.take()
                } else {
                    None
                }
            };
            drop(taken);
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
                let drained = map.drain().into_iter().map(|(_, e)| e).collect();
                if removed != 0 {
                    self.count.fetch_sub(removed, Ordering::Relaxed);
                }
                drained
            };
            for entry in entries {
                if let Some(tx) = entry.closed.get() {
                    tx.send_replace(true);
                }
            }
        }
        for slot in &self.transient_slots {
            let taken = {
                let mut guard = slot.entry.lock().unwrap_or_else(|e| e.into_inner());
                if guard.is_some() {
                    self.count.fetch_sub(1, Ordering::Relaxed);
                    self.transient_active.fetch_sub(1, Ordering::AcqRel);
                    guard.take()
                } else {
                    None
                }
            };
            drop(taken);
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
    closed: OnceLock<tokio::sync::watch::Sender<bool>>,
    proto_shard: usize,
}

/// Resources created by this operation stay provisional until publication.
pub(super) struct Context {
    table: Resources,
    module: &'static str,
    owner: Option<SocketOwner>,
    parent: Option<u64>,
    slots: sockets::SocketSlots,
    direct_poller: Option<Arc<sockets::DirectPoller>>,
    tick: Option<tokio::sync::watch::Sender<u64>>,
    bytes: usize,
    created_first: Option<u64>,
    created: Vec<u64>,
    owner_only: bool,
    proto_shard: usize,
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

    #[inline]
    pub(super) fn set_proto_shard(&mut self, shard: usize) {
        self.proto_shard = shard;
    }

    fn tick_receiver(&self) -> Option<tokio::sync::watch::Receiver<u64>> {
        self.tick.as_ref().map(|t| t.subscribe())
    }

    pub(super) fn direct_poller(&self) -> Option<Arc<sockets::DirectPoller>> {
        self.direct_poller.clone()
    }

    fn insert<T: Any + Send + Sync>(&mut self, value: T) -> Result<Value, String> {
        self.insert_with(|_| Ok(value))
    }

    /// Fast 1-slot transient handle path for short-lived `Incoming` streams
    /// (`accept_request -> read_request -> respond`). Avoids `ProtocolShard` write lock,
    /// `ActorShard` mutex, and `parent_children` mutex when the actor holds 1 stream at a time;
    /// falls back seamlessly to `insert()` when multiplexing or scoped.
    fn insert_transient<T: Any + Send + Sync>(&mut self, value: T) -> Result<Value, String> {
        if let (Some(owner), Some(parent_id)) = (&self.owner, self.parent) {
            if owner.actor_id != 0 && owner.scope.is_none() {
                let slot_idx = ProtocolTable::transient_slot_for_actor(owner.actor_id);
                let mut guard = self.table.transient_slots[slot_idx]
                    .entry
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                if guard.is_none() {
                    let slot = match self.slots.acquire() {
                        Ok(s) => s,
                        Err(e) => return Err(e.to_string()),
                    };
                    let id = self.table.alloc_transient_id(slot_idx);
                    let parent_alive = {
                        let map = self
                            .table
                            .shard(parent_id)
                            .entries
                            .read()
                            .unwrap_or_else(|e| e.into_inner());
                        map.contains_key(&parent_id)
                    };
                    if !parent_alive {
                        return Err("protocol handle was closed".into());
                    }
                    *guard = Some(TransientEntry {
                        id,
                        _slot: slot,
                        module: self.module,
                        actor_id: owner.actor_id,
                        parent_id,
                        proto_shard: self.proto_shard,
                        payload: Arc::new(value),
                    });
                    self.table.count.fetch_add(1, Ordering::Relaxed);
                    self.table.transient_active.fetch_add(1, Ordering::AcqRel);
                    drop(guard);
                    self.record_created(id);
                    return Ok(Value::U64(id));
                }
            }
        }
        self.insert(value)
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
            let closed = parent_entry.closed.get_or_init(|| tokio::sync::watch::channel(false).0).clone();
            Some((set, closed))
        } else {
            None
        };

        let id = self.table.alloc_id();
        let value = match build(id) {
            Ok(v) => v,
            Err(err) => {
                self.table
                    .shard(id)
                    .entries
                    .write()
                    .unwrap_or_else(|e| e.into_inner())
                    .cancel_reserved(id);
                return Err(err);
            }
        };
        let actor_id = self.owner.as_ref().map_or(0, |o| o.actor_id);
        let is_scoped = self.owner.as_ref().is_some_and(|o| o.scope.is_some());
        let entry = Entry {
            _slot: slot,
            module: self.module,
            owner: self.owner.clone().map(Arc::new),
            payload: Arc::new(value),
            parent: self.parent,
            children: OnceLock::new(),
            parent_children: parent_link.as_ref().map(|(set, _)| Arc::clone(set)),
            closed: OnceLock::new(),
            proto_shard: self.proto_shard,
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
        self.record_created(id);
        Ok(Value::U64(id))
    }

    fn get<T: Any + Send + Sync>(&self, id: u64) -> Result<Arc<T>, String> {
        if ProtocolTable::is_transient_id(id) {
            let slot = &self.table.transient_slots[ProtocolTable::transient_slot_for_id(id)];
            let guard = slot.entry.lock().unwrap_or_else(|e| e.into_inner());
            let caller_id = self.owner.as_ref().map(|o| o.actor_id);
            return guard
                .as_ref()
                .filter(|entry| {
                    entry.id == id
                        && entry.module == self.module
                        && (!self.owner_only || caller_id == Some(entry.actor_id))
                })
                .and_then(|entry| entry.payload.clone().downcast::<T>().ok())
                .ok_or_else(|| "unknown protocol handle or incorrect handle kind".into());
        }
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
        if ProtocolTable::is_transient_id(id) {
            let slot = &self.table.transient_slots[ProtocolTable::transient_slot_for_id(id)];
            let caller_id = self.owner.as_ref().map(|o| o.actor_id);
            let taken = {
                let mut guard = slot.entry.lock().unwrap_or_else(|e| e.into_inner());
                let Some(entry) = guard.as_ref().filter(|e| e.id == id && e.module == self.module) else {
                    return Ok(false);
                };
                if caller_id != Some(entry.actor_id) {
                    return Err("only the controlling Actor can close this protocol handle".into());
                }
                self.table.count.fetch_sub(1, Ordering::Relaxed);
                self.table.transient_active.fetch_sub(1, Ordering::AcqRel);
                guard.take()
            };
            drop(taken);
            return Ok(true);
        }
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
            created_first: None,
            created: vec![],
            owner_only: false,
            proto_shard: 0,
        }
    }

    #[inline]
    fn record_created(&mut self, id: u64) {
        if self.created_first.is_none() {
            self.created_first = Some(id);
        } else {
            self.created.push(id);
        }
    }

    pub(super) fn publish(&mut self) {
        self.created_first = None;
        self.created.clear();
    }
}

impl Drop for Context {
    fn drop(&mut self) {
        if let Some(id) = self.created_first.take() {
            self.table.remove_entry(id);
        }
        for id in self.created.drain(..) {
            self.table.remove_entry(id);
        }
    }
}

// Lock-free / sharded protocol hub shared directly across all Cel workers.
// Eliminates the Shard-0 single-thread funnel, `Vec<Pending>` O(N) polling,
// per-op `oneshot::channel`, and periodic full-table retirement scans.

struct InlineTokioShard {
    rt: std::sync::Mutex<Option<tokio::runtime::Runtime>>,
    handle: tokio::runtime::Handle,
    wake: tokio::sync::Notify,
    woke_cel: AtomicBool,
    in_block_on: AtomicBool,
    home_ticks: AtomicU64,
}

struct InlineTokioPool {
    shards: Box<[InlineTokioShard]>,
}

thread_local! {
    static CURRENT_INLINE_TOKIO: std::cell::Cell<Option<*const InlineTokioShard>> =
        const { std::cell::Cell::new(None) };
}

struct InlineTokioGuard {
    prev: Option<*const InlineTokioShard>,
}

impl InlineTokioGuard {
    #[inline]
    fn enter(shard: &InlineTokioShard) -> Self {
        let prev = CURRENT_INLINE_TOKIO.with(|c| c.replace(Some(shard as *const InlineTokioShard)));
        Self { prev }
    }
}

impl Drop for InlineTokioGuard {
    #[inline]
    fn drop(&mut self) {
        CURRENT_INLINE_TOKIO.with(|c| c.set(self.prev));
    }
}

#[inline]
fn notify_current_inline_tokio() {
    CURRENT_INLINE_TOKIO.with(|c| {
        if let Some(ptr) = c.get() {
            // SAFETY: `ptr` points to an `InlineTokioShard` owned by `Arc<ProtocolHub>`
            // held alive by the active `DirectIdlePoll` stack frame executing `block_on`.
            let shard = unsafe { &*ptr };
            shard.woke_cel.store(true, Ordering::Release);
            shard.wake.notify_one();
        }
    });
}

pub(super) struct ActiveOpGuard {
    active: Arc<AtomicUsize>,
}

impl Drop for ActiveOpGuard {
    fn drop(&mut self) {
        self.active.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Lightweight direct-wait completion slot for HTTP/2 and HTTP/3 parked ops.
/// Bypasses `WaitRegistry::register`, `Arc<WakeActor>`, `Box<Slot>`, `Box<AwaitRequest>`,
/// `Budget::reserve`, `Effect`, and `Job`.
pub(crate) struct DirectProtoSlot {
    actor: std::sync::Weak<ScheduledActor>,
    token: u64,
    cancelled: AtomicBool,
    deadline: Option<Instant>,
    deadline_is_fault: bool,
    result: std::sync::Mutex<Option<Result<Value, String>>>,
}

impl DirectProtoSlot {
    pub(super) fn new(
        actor: std::sync::Weak<ScheduledActor>,
        token: u64,
        deadline: Option<Instant>,
        deadline_is_fault: bool,
    ) -> Arc<Self> {
        Arc::new(Self {
            actor,
            token,
            cancelled: AtomicBool::new(false),
            deadline,
            deadline_is_fault,
            result: std::sync::Mutex::new(None),
        })
    }

    #[inline]
    pub(crate) fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
    }

    #[inline]
    pub(crate) fn take_result(&self) -> Option<Result<Value, String>> {
        self.result.lock().unwrap_or_else(|e| e.into_inner()).take()
    }

    #[inline]
    pub(super) fn is_live(&self, shared: &Shared, now: Instant) -> bool {
        !self.cancelled.load(Ordering::Acquire)
            && !shared.closed.load(Ordering::Acquire)
            && self.actor.strong_count() > 0
            && !self.deadline.is_some_and(|d| now >= d)
    }

    pub(super) fn finish(&self, result: Result<Value, String>, mut cx: Option<Context>) {
        if self.cancelled.swap(true, Ordering::AcqRel) {
            drop(cx);
            return;
        }
        let actor = self.actor.upgrade().filter(|a| a.is_direct_protocol_live(self.token));
        if actor.is_some() && result.is_ok() {
            if let Some(c) = cx.as_mut() {
                c.publish();
            }
        }
        drop(cx);
        *self.result.lock().unwrap_or_else(|e| e.into_inner()) = Some(result);
        if let Some(actor) = actor {
            actor.complete_direct_protocol(self.token, false);
        }
        notify_current_inline_tokio();
    }

    pub(super) fn finish_expired(&self, cx: Option<Context>) {
        drop(cx);
        if self.cancelled.swap(true, Ordering::AcqRel) {
            return;
        }
        if self.deadline_is_fault {
            if let Some(actor) = self.actor.upgrade() {
                actor.complete_direct_protocol(self.token, true);
            }
        } else {
            *self.result.lock().unwrap_or_else(|e| e.into_inner()) =
                Some(Err("protocol operation cancelled or timed out".into()));
            if let Some(actor) = self.actor.upgrade() {
                actor.complete_direct_protocol(self.token, false);
            }
        }
        notify_current_inline_tokio();
    }
}

pub(super) struct DirectWaiterSlot(Arc<DirectProtoSlot>);

impl Drop for DirectWaiterSlot {
    fn drop(&mut self) {
        if !self.0.cancelled.swap(true, Ordering::AcqRel) {
            *self.0.result.lock().unwrap_or_else(|e| e.into_inner()) =
                Some(Err("protocol handle was closed".into()));
            if let Some(actor) = self.0.actor.upgrade() {
                actor.complete_direct_protocol(self.0.token, false);
            }
            notify_current_inline_tokio();
        }
    }
}

#[allow(clippy::large_enum_variant)]
pub(super) enum ProtoWaiter {
    Job {
        hub: Arc<ProtocolHub>,
        shared: Arc<Shared>,
        job: Job,
        _active: ActiveOpGuard,
    },
    Direct {
        slot: DirectWaiterSlot,
        shared: Arc<Shared>,
        _active: ActiveOpGuard,
    },
}

impl ProtoWaiter {
    #[inline]
    pub(super) fn is_live(&self, now: Instant) -> bool {
        match self {
            Self::Job { shared, job, .. } => {
                live(shared, &job.effect) && (job.unbounded_accept || now < job.deadline)
            }
            Self::Direct { slot, shared, .. } => slot.0.is_live(shared, now),
        }
    }

    #[inline]
    pub(super) fn finish(self, result: Result<Value, String>, cx: Option<Context>) {
        match self {
            Self::Job { hub, job, .. } => hub.finish_job(job, result, cx),
            Self::Direct { slot, .. } => slot.0.finish(result, cx),
        }
    }

    #[inline]
    pub(super) fn finish_expired(self, cx: Option<Context>) {
        match self {
            Self::Job { hub, job, .. } => {
                drop(cx);
                hub.finish_job(
                    job,
                    Err("protocol operation cancelled or timed out".into()),
                    None,
                );
            }
            Self::Direct { slot, .. } => slot.0.finish_expired(cx),
        }
    }

    #[inline]
    pub(super) fn finish_closed(self, msg: &'static str, cx: Option<Context>) {
        match self {
            Self::Job { hub, job, .. } => {
                drop(cx);
                hub.finish_job(job, Err(msg.into()), None);
            }
            Self::Direct { slot, .. } => {
                drop(cx);
                slot.0.finish(Err(msg.into()), None);
            }
        }
    }
}

pub(super) enum ParkOutcome {
    Parked,
    Immediate(Result<Value, String>),
}

pub(crate) enum ProtocolInlineOutcome {
    Ready(Result<Value, Fault>),
    Parked(Arc<DirectProtoSlot>),
    Fallback,
}

pub(super) struct ProtocolHub {
    table: Resources,
    slots: sockets::SocketSlots,
    direct_poller: Arc<sockets::DirectPoller>,
    workers: usize,
    next_proto_shard: AtomicUsize,
    scheduler: OnceLock<cel_scheduler::SchedulerHandle>,
    inline_tokio: OnceLock<Result<InlineTokioPool, String>>,
    shutting_down: AtomicBool,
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
            next_proto_shard: AtomicUsize::new(0),
            scheduler: OnceLock::new(),
            inline_tokio: OnceLock::new(),
            shutting_down: AtomicBool::new(false),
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

    #[inline]
    pub(super) fn lookup_direct_ws(&self, id: u64, actor_id: u64) -> Option<Arc<ws::Session>> {
        let map = self
            .table
            .shard(id)
            .entries
            .read()
            .unwrap_or_else(|e| e.into_inner());
        let entry = map.get(&id).filter(|entry| {
            entry.module == "ws"
                && entry
                    .owner
                    .as_ref()
                    .is_some_and(|o| o.actor_id == actor_id)
        })?;
        #[cfg(target_os = "linux")]
        {
            entry
                .payload
                .clone()
                .downcast::<ws::WsEntry>()
                .ok()
                .map(|entry| Arc::clone(&entry.0))
        }
        #[cfg(not(target_os = "linux"))]
        {
            entry.payload.clone().downcast::<ws::Session>().ok()
        }
    }

    #[inline]
    pub(super) fn close_protocol_handle(&self, id: u64, module: &'static str, actor_id: u64) {
        self.table.close_if_owned(id, module, actor_id);
    }

    #[inline]
    pub(super) fn wake_direct_protocol(&self, id: u64) -> bool {
        enum Target {
            Udp(Arc<sockets::DirectUdp>),
            #[cfg(target_os = "linux")]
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
                #[cfg(target_os = "linux")]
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
            #[cfg(target_os = "linux")]
            Some(Target::Ws(s)) => s.wake_direct_reader(true, false),
            None => false,
        }
    }

    #[inline]
    pub(super) fn expire_direct_protocol(&self, id: u64, now: Instant) {
        enum Target {
            Udp(Arc<sockets::DirectUdp>),
            #[cfg(target_os = "linux")]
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
                #[cfg(target_os = "linux")]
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
            #[cfg(target_os = "linux")]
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

    pub(super) fn attach_scheduler(&self, scheduler: cel_scheduler::SchedulerHandle) {
        let _ = self.scheduler.set(scheduler);
    }

    #[inline]
    pub(super) fn has_inline_tokio(&self) -> bool {
        self.inline_tokio.get().is_some() && !self.shutting_down.load(Ordering::Acquire)
    }

    fn protocol_runtime(&self, shard_key: usize) -> Result<(&tokio::runtime::Handle, usize), String> {
        if self.scheduler.get().is_some() {
            let pool = match self.inline_tokio.get_or_init(|| {
                let count = self.workers.max(1);
                let mut shards = Vec::with_capacity(count);
                for _ in 0..count {
                    let rt = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .map_err(|e| e.to_string())?;
                    let handle = rt.handle().clone();
                    shards.push(InlineTokioShard {
                        rt: std::sync::Mutex::new(Some(rt)),
                        handle,
                        wake: tokio::sync::Notify::new(),
                        woke_cel: AtomicBool::new(false),
                        in_block_on: AtomicBool::new(false),
                        home_ticks: AtomicU64::new(0),
                    });
                }
                Ok(InlineTokioPool {
                    shards: shards.into_boxed_slice(),
                })
            }) {
                Ok(pool) => pool,
                Err(e) => return Err(e.clone()),
            };
            let idx = shard_key % pool.shards.len();
            return Ok((&pool.shards[idx].handle, idx));
        }
        let (handle, idx, _) = shared_protocol_handle_indexed(self.workers, shard_key)?;
        Ok((handle, idx))
    }

    #[inline]
    fn notify_tokio_shard(&self, shard_idx: usize) {
        let Some(Ok(pool)) = self.inline_tokio.get() else { return; };
        let idx = shard_idx % pool.shards.len();
        if !pool.shards[idx].in_block_on.load(Ordering::Acquire) {
            if let Some(sched) = self.scheduler.get() {
                sched.wake_idle_worker(idx);
            }
        }
    }

    #[inline]
    fn try_pump_tokio_shard(&self, shard_idx: usize) {
        let Some(Ok(pool)) = self.inline_tokio.get() else { return; };
        let idx = shard_idx % pool.shards.len();
        let shard = &pool.shards[idx];
        if !shard.in_block_on.load(Ordering::Acquire) {
            let _ = Self::poll_one_shard_nonblocking(shard);
            if !shard.in_block_on.load(Ordering::Acquire) {
                if let Some(sched) = self.scheduler.get() {
                    sched.wake_idle_worker(idx);
                }
            }
        }
    }

    #[inline]
    pub(super) fn poll_tokio_home_throttled(&self, worker_index: usize) -> bool {
        let Some(Ok(pool)) = self.inline_tokio.get() else { return false; };
        let idx = worker_index % pool.shards.len();
        if (pool.shards[idx].home_ticks.fetch_add(1, Ordering::Relaxed) & 15) != 0 {
            return false;
        }
        self.poll_tokio_nonblocking(worker_index)
    }

    fn poll_one_shard_nonblocking(shard: &InlineTokioShard) -> Option<bool> {
        let guard = shard.rt.try_lock().ok()?;
        let rt = guard.as_ref()?;
        shard.woke_cel.store(false, Ordering::Relaxed);
        let _tls = InlineTokioGuard::enter(shard);
        rt.block_on(tokio::task::yield_now());
        drop(_tls);
        Some(shard.woke_cel.swap(false, Ordering::AcqRel))
    }

    pub(super) fn poll_tokio_nonblocking(&self, worker_index: usize) -> bool {
        let Some(Ok(pool)) = self.inline_tokio.get() else { return false; };
        if self.shutting_down.load(Ordering::Acquire) {
            return false;
        }
        let n = pool.shards.len();
        let idx = worker_index % n;
        if Self::poll_one_shard_nonblocking(&pool.shards[idx]).unwrap_or(false) {
            return true;
        }
        if n > 1 && (self.active_async_ops.load(Ordering::Acquire) > 0 || self.table.len() > 0) {
            let tick = pool.shards[idx].home_ticks.load(Ordering::Relaxed) as usize;
            let start = (idx + 1 + (tick % (n - 1))) % n;
            for offset in 0..(n - 1) {
                let peer_idx = (start + offset) % n;
                if peer_idx == idx {
                    continue;
                }
                let peer = &pool.shards[peer_idx];
                if peer.in_block_on.load(Ordering::Acquire) {
                    continue;
                }
                if let Some(woke) = Self::poll_one_shard_nonblocking(peer) {
                    if woke {
                        return true;
                    }
                    break;
                }
            }
        }
        false
    }

    pub(super) fn poll_tokio_blocking(
        &self,
        worker_index: usize,
        timeout_ms: i32,
        should_park: &dyn Fn() -> bool,
    ) -> Option<bool> {
        let Some(Ok(pool)) = self.inline_tokio.get() else { return None; };
        if self.shutting_down.load(Ordering::Acquire) {
            return None;
        }
        if self.active_async_ops.load(Ordering::Acquire) == 0 && self.table.len() == 0 {
            return None;
        }
        let idx = worker_index % pool.shards.len();
        let shard = &pool.shards[idx];
        let Ok(guard) = shard.rt.try_lock() else { return None; };
        let rt = guard.as_ref()?;
        struct BlockOnGuard<'a>(&'a AtomicBool);
        impl Drop for BlockOnGuard<'_> {
            fn drop(&mut self) {
                self.0.store(false, Ordering::Release);
            }
        }
        shard.woke_cel.store(false, Ordering::Relaxed);
        shard.in_block_on.store(true, Ordering::SeqCst);
        let _block_on = BlockOnGuard(&shard.in_block_on);
        let _tls = InlineTokioGuard::enter(shard);
        rt.block_on(async {
            let notified = shard.wake.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if !should_park()
                || shard.woke_cel.load(Ordering::Acquire)
                || self.shutting_down.load(Ordering::Acquire)
            {
                return;
            }
            if timeout_ms < 0 {
                notified.await;
            } else {
                let sleep = tokio::time::sleep(Duration::from_millis(timeout_ms.max(1) as u64));
                tokio::pin!(sleep);
                tokio::select! {
                    biased;
                    _ = &mut notified => {}
                    _ = &mut sleep => {}
                }
            }
        });
        drop(_tls);
        drop(_block_on);
        Some(shard.woke_cel.swap(false, Ordering::AcqRel))
    }

    pub(super) fn wake_tokio_worker(&self, worker_index: usize) {
        if let Some(Ok(pool)) = self.inline_tokio.get() {
            let idx = worker_index % pool.shards.len();
            pool.shards[idx].wake.notify_one();
        }
    }

    pub(super) fn wake_tokio_all(&self) {
        if let Some(Ok(pool)) = self.inline_tokio.get() {
            for shard in pool.shards.iter() {
                shard.wake.notify_one();
            }
        }
    }

    pub(super) fn shutdown(&self) {
        self.shutting_down.store(true, Ordering::Release);
        self.shutdown.send_replace(true);
        self.wake_tokio_all();
        self.table.clear();
        let mut guard = self
            .deferred_replies
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard.clear();
        self.has_deferred.store(false, Ordering::Release);
        if let Some(Ok(pool)) = self.inline_tokio.get() {
            let mut rts = Vec::new();
            for shard in pool.shards.iter() {
                shard.wake.notify_one();
                if let Some(rt) = shard.rt.lock().unwrap_or_else(|e| e.into_inner()).take() {
                    rts.push(rt);
                }
            }
            if !rts.is_empty() {
                if tokio::runtime::Handle::try_current().is_ok() {
                    let _ = std::thread::spawn(move || {
                        for rt in rts {
                            rt.shutdown_background();
                        }
                    });
                } else {
                    for rt in rts {
                        rt.shutdown_background();
                    }
                }
            }
        }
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
            owner: Some((*owner).clone()),
            parent: None,
            slots: self.slots.clone(),
            direct_poller: Some(Arc::clone(&self.direct_poller)),
            tick: Some(self.tick.clone()),
            bytes: 0,
            created_first: None,
            created: adopted,
            owner_only: false,
            proto_shard: 0,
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
        } else {
            notify_current_inline_tokio();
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

    /// Quick pre-check before `admission_parts` so ops that always use the full
    /// Tokio spawn path (`http2`/`http3` `connect`/`listen`/`accept`) skip duplicate validation.
    #[inline]
    pub(super) fn is_sync_inline_candidate(callee: &str) -> bool {
        let Some((module, op)) = callee.strip_prefix("std::").and_then(|s| s.split_once("::")) else {
            return false;
        };
        if !matches!(module, "ws" | "udp" | "port" | "http2" | "http3" | "fs_watch") {
            return false;
        }
        !matches!(
            (module, op),
            ("http2" | "http3", "connect" | "listen" | "accept")
        )
    }

    #[inline]
    fn resolve_shard_key(&self, args: &[Value], alloc_new: bool) -> usize {
        match args.first() {
            Some(Value::U64(id)) => self.table.proto_shard_for(*id).unwrap_or(*id as usize),
            _ if alloc_new => self.next_proto_shard.fetch_add(1, Ordering::Relaxed),
            _ => 0,
        }
    }

    /// Zero-suspend synchronous fast path AND direct-park fast path for HTTP/2 & HTTP/3
    /// called directly from a Cel worker before allocating a `WaitRegistry` ticket,
    /// `Arc<WakeActor>`, `Box<Slot>`, `Box<AwaitRequest>`, `Effect`, or `Job`.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn try_run_inline_or_park(
        self: &Arc<Self>,
        callee: &str,
        args: &[Value],
        owner: SocketOwner,
        max_bytes: usize,
        shared: &Arc<Shared>,
        actor: &Arc<ScheduledActor>,
        deadline: Option<Instant>,
        deadline_is_fault: bool,
        can_direct_park: bool,
        arm_direct: impl FnOnce() -> u64,
    ) -> ProtocolInlineOutcome {
        let Some((module, op)) = callee.strip_prefix("std::").and_then(|s| s.split_once("::")) else {
            return ProtocolInlineOutcome::Fallback;
        };
        let module = match module {
            "ws" => "ws",
            "udp" => "udp",
            "port" => "port",
            "http2" => "http2",
            "http3" => "http3",
            "fs_watch" => "fs_watch",
            _ => return ProtocolInlineOutcome::Fallback,
        };
        if matches!(
            (module, op),
            ("http2" | "http3", "connect" | "listen" | "accept")
        ) {
            return ProtocolInlineOutcome::Fallback;
        }
        let owner_scoped = owner.scope.is_some();
        let owner_only = matches!(
            (module, op),
            ("ws", "recv" | "send") | (_, "read_request" | "respond")
        );
        let shard_key = if matches!(module, "http2" | "http3") {
            self.resolve_shard_key(args, false)
        } else {
            0
        };
        let need_poller_tick = !matches!(module, "http2" | "http3");
        let mut cx = Context {
            table: self.table.clone(),
            module,
            owner: Some(owner),
            parent: if op == "accept_request" {
                match args.first() {
                    Some(Value::U64(h)) => Some(*h),
                    _ => None,
                }
            } else {
                None
            },
            slots: self.slots.clone(),
            direct_poller: if need_poller_tick { Some(Arc::clone(&self.direct_poller)) } else { None },
            tick: if need_poller_tick { Some(self.tick.clone()) } else { None },
            bytes: max_bytes,
            created_first: None,
            created: Vec::new(),
            owner_only,
            proto_shard: shard_key,
        };

        // 1. Synchronous O(1) inline fast paths (zero suspend).
        let sync_result = if op == "close" {
            Some(match args {
                [Value::U64(id)] => cx.close(*id).map(Value::Bool),
                _ => Err("close requires a handle".into()),
            })
        } else if module == "udp" {
            udp::try_run_sync(&mut cx, op, args)
        } else if module == "http2" && matches!(op, "accept_request" | "read_request" | "respond") {
            let out = http2::try_run_sync(&mut cx, op, args);
            if out.is_some() && op == "respond" {
                if let Ok((_, shard_idx)) = self.protocol_runtime(shard_key) {
                    self.try_pump_tokio_shard(shard_idx);
                }
            }
            out
        } else if matches!((module, op), ("http2" | "http3", "request")) {
            None
        } else {
            let sk = if matches!(module, "http2" | "http3") {
                shard_key
            } else {
                self.resolve_shard_key(args, false)
            };
            let Ok((runtime, shard_idx)) = self.protocol_runtime(sk) else {
                return ProtocolInlineOutcome::Fallback;
            };
            cx.set_proto_shard(shard_idx);
            let out = {
                let _guard = runtime.enter();
                match module {
                    "udp" => udp::try_run_sync(&mut cx, op, args),
                    "http2" => http2::try_run_sync(&mut cx, op, args),
                    "http3" => http3::try_run_sync(&mut cx, op, args),
                    "ws" => ws::try_run_sync(&mut cx, op, args),
                    "fs_watch" => fs_watch::try_run_sync(&mut cx, &shared.config.root, &shared.config.environment, op, args),
                    _ => None,
                }
            };
            if out.is_some() && matches!(op, "respond") {
                self.try_pump_tokio_shard(shard_idx);
            }
            out
        };

        if let Some(res) = sync_result {
            if res.is_ok() {
                cx.publish();
            }
            let val = match res {
                Ok(v) => Value::Ok(Box::new(v)),
                Err(msg) => Value::Err(Box::new(Value::Text(msg))),
            };
            return ProtocolInlineOutcome::Ready(Ok(val));
        }

        // 2. Direct protocol wait slot for HTTP/2 and HTTP/3 parked ops.
        let direct_parkable = can_direct_park
            && !owner_scoped
            && !self.shutting_down.load(Ordering::Acquire)
            && deadline.is_none_or(|d| d >= Instant::now() + Duration::from_millis(60))
            && matches!(
                (module, op),
                ("http2", "accept_request" | "request" | "read_request")
                    | ("http3", "accept_request" | "request")
            );
        if !direct_parkable {
            return ProtocolInlineOutcome::Fallback;
        }
        let Ok((runtime, shard_idx)) = self.protocol_runtime(shard_key) else {
            return ProtocolInlineOutcome::Fallback;
        };
        cx.set_proto_shard(shard_idx);
        let token = arm_direct();
        let slot = DirectProtoSlot::new(Arc::downgrade(actor), token, deadline, deadline_is_fault);
        let active = self.enter_active_op(runtime);
        let waiter = ProtoWaiter::Direct {
            slot: DirectWaiterSlot(Arc::clone(&slot)),
            shared: Arc::clone(shared),
            _active: active,
        };
        let parked = match (module, op) {
            ("http2", "accept_request") => http2::try_park_accept_waiter(cx, args, waiter),
            ("http2", "read_request") => {
                let _guard = runtime.enter();
                http2::try_park_read_request_waiter(cx, args, waiter)
            }
            ("http2", "request") => {
                let _guard = runtime.enter();
                http2::try_park_request_waiter_ref(cx, args, waiter)
            }
            ("http3", "accept_request") => http3::try_park_accept_waiter(cx, args, waiter),
            ("http3", "request") => {
                let _guard = runtime.enter();
                http3::try_park_request_waiter_ref(cx, args, waiter)
            }
            _ => Err(()),
        };
        match parked {
            Ok(ParkOutcome::Parked) => {
                if op == "request" {
                    self.try_pump_tokio_shard(shard_idx);
                } else {
                    self.notify_tokio_shard(shard_idx);
                }
                ProtocolInlineOutcome::Parked(slot)
            }
            Ok(ParkOutcome::Immediate(res)) => {
                let val = match res {
                    Ok(v) => Value::Ok(Box::new(v)),
                    Err(msg) => Value::Err(Box::new(Value::Text(msg))),
                };
                ProtocolInlineOutcome::Ready(Ok(val))
            }
            Err(()) => {
                slot.cancel();
                ProtocolInlineOutcome::Fallback
            }
        }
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
            "fs_watch" => "fs_watch",
            _ => unreachable!(),
        };
        let op_str: &'static str = match op {
            "listen" => "listen",
            "local_addr" => "local_addr",
            "accept" => "accept",
            "accept_protocols" => "accept_protocols",
            "connect" => "connect",
            "connect_protocols" => "connect_protocols",
            "handshake_info" => "handshake_info",
            "exit_status" => "exit_status",
            "os_pid" => "os_pid",
            "close_stdin" => "close_stdin",
            "run" => "run",
            "request" => "request",
            "accept_request" => "accept_request",
            "read_request" => "read_request",
            "respond" => "respond",
            "close" => "close",
            "send" => "send",
            "recv" => "recv",
            "bind" => "bind",
            "send_to" => "send_to",
            "recv_from" => "recv_from",
            "open" => "open",
            "read" => "read",
            "write" => "write",
            "wait" => "wait",
            "kill" => "kill",
            "set_filter" => "set_filter",
            "watch" => "watch",
            "unwatch" => "unwatch",
            "backend" => "backend",
            "platform_info" => "platform_info",
            "watched_count" => "watched_count",
            "inject_overflow" => "inject_overflow",
            _ => {
                let owned = op.to_owned();
                return self.finish_job(job, Err(format!("unknown protocol operation: {owned}")), None);
            }
        };
        let args = job.effect.take_arguments();
        let owner_only = matches!(
            (module, op_str),
            ("ws", "recv" | "send") | (_, "read_request" | "respond")
        );
        let owner = SocketOwner::for_effect(
            &job.effect,
            job.effect.socket_owner(),
        );
        let shard_key = self.resolve_shard_key(&args, matches!(op_str, "listen" | "connect"));
        let mut cx = Context {
            table: self.table.clone(),
            module,
            owner: Some(owner.clone()),
            parent: if op_str == "accept_request" {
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
            created_first: None,
            created: Vec::new(),
            owner_only,
            proto_shard: shard_key,
        };

        // Synchronous O(1) fast paths executed directly on the calling Cel worker
        // (zero Tokio spawn, zero cross-thread hop).
        if op_str == "close" {
            let result = match args.as_slice() {
                [Value::U64(id)] => cx.close(*id).map(Value::Bool),
                _ => Err("close requires a handle".into()),
            };
            self.finish_job(job, result, Some(cx));
            return;
        }
        let (runtime, shard_idx) = match self.protocol_runtime(shard_key) {
            Ok(v) => v,
            Err(e) => {
                self.finish_job(job, Err(e), None);
                return;
            }
        };
        cx.set_proto_shard(shard_idx);
        let sync_result = if matches!(
            (module, op_str),
            ("http2" | "http3", "request" | "accept_request" | "connect" | "listen" | "accept")
        ) {
            None
        } else {
            let _guard = runtime.enter();
            match module {
                "udp" => udp::try_run_sync(&mut cx, op_str, &args),
                "http2" => http2::try_run_sync(&mut cx, op_str, &args),
                "http3" => http3::try_run_sync(&mut cx, op_str, &args),
                "ws" => ws::try_run_sync(&mut cx, op_str, &args),
                "fs_watch" => fs_watch::try_run_sync(&mut cx, &shared.config.root, &shared.config.environment, op_str, &args),
                _ => None,
            }
        };
        if let Some(result) = sync_result {
            self.finish_job(job, result, Some(cx));
            return;
        }

        // Zero-spawn direct waiter paths for HTTP/2 and HTTP/3 server ops:
        // park directly inside the connection driver without spawning a Tokio task.
        if module == "http2" && op_str == "accept_request" {
            let active_guard = self.enter_active_op(runtime);
            match http2::try_park_accept(
                cx,
                &args,
                Arc::clone(self),
                Arc::clone(&shared),
                job,
                active_guard,
            ) {
                Ok(()) => { self.notify_tokio_shard(shard_idx); return; }
                Err((returned_cx, returned_job)) => {
                    cx = returned_cx;
                    job = returned_job;
                }
            }
        }
        if module == "http2" && op_str == "read_request" {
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
                Ok(()) => { self.notify_tokio_shard(shard_idx); return; }
                Err((returned_cx, returned_job)) => {
                    cx = returned_cx;
                    job = returned_job;
                }
            }
        }
        if module == "http3" && op_str == "accept_request" {
            let active_guard = self.enter_active_op(runtime);
            match http3::try_park_accept(
                cx,
                &args,
                Arc::clone(self),
                Arc::clone(&shared),
                job,
                active_guard,
            ) {
                Ok(()) => { self.notify_tokio_shard(shard_idx); return; }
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
        if module == "http3" && op_str == "request" {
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
                Ok(()) => { self.notify_tokio_shard(shard_idx); return; }
                Err((returned_cx, returned_args, returned_job)) => {
                    cx = returned_cx;
                    args = returned_args;
                    job = returned_job;
                }
            }
        }
        if module == "http2" && op_str == "request" {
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
                Ok(()) => { self.notify_tokio_shard(shard_idx); return; }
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
                        Some(entry.closed.get_or_init(|| tokio::sync::watch::channel(false).0).clone()),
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
                    .map_or((None, None), |entry| (Some(entry.closed.get_or_init(|| tokio::sync::watch::channel(false).0).clone()), None)),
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
                let op = op_str;
                match module {
                    "udp" => udp::run(&mut cx, op, args).await,
                    "port" => port::run(&mut cx, port_policy.as_ref().unwrap(), op, args).await,
                    "ws" => ws::run(&mut cx, op, args).await,
                    "http2" => http2::run(&mut cx, op, args).await,
                    "fs_watch" => fs_watch::run(&mut cx, &shared.config.root, &shared.config.environment, op, args).await,
                    _ => http3::run(&mut cx, op, args).await,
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
        self.notify_tokio_shard(shard_idx);
    }
}

/// Process-wide sharded single-threaded (`current_thread`) Tokio runtime pool for
/// protocol I/O drivers (HTTP/2, HTTP/3, WebSocket, UDP).
/// Each shard runs on a dedicated OS thread with zero work-stealing or cross-worker
/// task migration, keeping each connection driver pinned to one thread identically on
/// Linux and Windows.
pub(super) fn shared_protocol_handle_indexed(
    workers: usize,
    shard_key: usize,
) -> Result<(&'static tokio::runtime::Handle, usize, usize), String> {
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
    let idx = shard_key % handles.len();
    Ok((&handles[idx], idx, handles.len()))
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
    let shape_ok = match result_shape {
        Some(ValueShape::Result(ok, err)) if matches!(err.as_ref(), ValueShape::HeapText) => {
            match (out, ok.as_ref()) {
                ("u64", ValueShape::U64)
                | ("String", ValueShape::HeapText)
                | ("bool", ValueShape::Bool)
                | ("Binary", ValueShape::Binary) => true,
                ("Vec<Binary>", ValueShape::Vector(inner)) => {
                    matches!(inner.as_ref(), ValueShape::Binary)
                }
                ("{String,u64}", other) => {
                    static SHAPE: OnceLock<ValueShape> = OnceLock::new();
                    other == SHAPE.get_or_init(|| ValueShape::tuple([ValueShape::HeapText, ValueShape::U64]))
                }
                ("{String,u64,Binary}", other) => {
                    static SHAPE: OnceLock<ValueShape> = OnceLock::new();
                    other == SHAPE.get_or_init(|| ValueShape::tuple([ValueShape::HeapText, ValueShape::U64, ValueShape::Binary]))
                }
                ("Vec<String>", other) => {
                    static SHAPE: OnceLock<ValueShape> = OnceLock::new();
                    other == SHAPE.get_or_init(|| ValueShape::Vector(Box::new(ValueShape::HeapText)))
                }
                _ => false,
            }
        }
        _ => false,
    };
    if !shape_ok || params.len() != arguments.len() {
        return Err(invalid("protocol signature mismatch"));
    }
    let mut size = 128;
    for ((field, kind), v) in params.iter().zip(arguments) {
        size += match (*kind, v) {
            ("u64", Value::U64(_)) => 8,
            ("bool", Value::Bool(_)) => 1,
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
            ("Vec<String>", Value::Vector { elements, .. }) if elements.len() <= 512 => {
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
            created_first: None,
            created: vec![],
            owner_only: false,
            proto_shard: 0,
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
            created_first: None,
            created: vec![],
            owner_only: false,
            proto_shard: 0,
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
            assert!(child_ctx.close(cid).unwrap());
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
        assert!(parent_ctx.close(parent_id).unwrap());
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
        assert!(!parent_ctx.close(parent_id).unwrap());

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
            created_first: None,
            created: vec![],
            owner_only: false,
            proto_shard: 0,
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
                created_first: None,
                created: vec![],
                owner_only: false,
                proto_shard: 0,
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

    #[test]
    fn direct_waiter_slot_drop_completes_slot_with_error() {
        let slot = DirectProtoSlot::new(std::sync::Weak::new(), 7, None, false);
        let guard = DirectWaiterSlot(Arc::clone(&slot));
        drop(guard);
        assert!(slot.cancelled.load(Ordering::Acquire));
        let res = slot.take_result();
        match res {
            Some(Err(msg)) => assert!(msg.contains("closed"), "unexpected err: {msg}"),
            other => panic!("expected closed error on dropped waiter, got {other:?}"),
        }
    }

    #[test]
    fn insert_transient_rejects_closed_parent() {
        let table = Arc::new(ProtocolTable::default());
        let slots = sockets::SocketSlots::new(64);
        let owner = SocketOwner { actor: std::sync::Weak::new(), actor_id: 42, scope: None };
        let mut parent_ctx = Context {
            table: Arc::clone(&table),
            module: "http2",
            owner: Some(owner.clone()),
            parent: None,
            slots: slots.clone(),
            direct_poller: None,
            tick: None,
            bytes: 4096,
            created_first: None,
            created: vec![],
            owner_only: false,
            proto_shard: 0,
        };
        let Value::U64(parent_id) = parent_ctx.insert(1u64).unwrap() else {
            panic!("parent handle");
        };
        parent_ctx.publish();
        assert!(parent_ctx.close(parent_id).unwrap());

        let mut child_ctx = Context {
            table: Arc::clone(&table),
            module: "http2",
            owner: Some(owner),
            parent: Some(parent_id),
            slots,
            direct_poller: None,
            tick: None,
            bytes: 4096,
            created_first: None,
            created: vec![],
            owner_only: false,
            proto_shard: 0,
        };
        let err = child_ctx.insert_transient(2u64).unwrap_err();
        assert!(err.contains("closed"), "unexpected err: {err}");
        assert_eq!(table.len(), 0);
        assert_eq!(table.transient_active.load(Ordering::Acquire), 0);
    }
}
