//! Four-level 64-slot bitmap hierarchical timing wheel with intrusive doubly-linked
//! buckets, compact generational slab slots, and exact sub-millisecond `Instant` ordering.

use std::num::NonZeroU64;
use std::ops::{Index, IndexMut};
use std::sync::atomic::{AtomicU32, AtomicU8, Ordering};
use std::time::Instant;

const LEVELS: usize = 6;
const SLOTS: usize = 64;
const NONE: u32 = u32::MAX;
const OVERFLOW_BUCKET: u16 = (LEVELS * SLOTS) as u16;
const NODES_PER_CHUNK: usize = 256;
const ASCENDING: u8 = 1;
const DESCENDING: u8 = 2;
const UNKNOWN_ORDER: u8 = 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TimerHandle(NonZeroU64);

impl TimerHandle {
    #[inline]
    pub fn raw(self) -> u64 {
        self.0.get()
    }

    #[inline]
    pub fn from_raw(raw: u64) -> Option<Self> {
        NonZeroU64::new(raw).map(Self)
    }
}

struct Node<T> {
    at: Instant,
    order: u64,
    generation: u32,
    prev: u32,
    next: u32,
    bucket: u16,
    payload: Option<T>,
}

struct SlabChunk<T> {
    nodes: Vec<Node<T>>,
    live: u16,
}

// Keep live nodes in place when the slab grows or reclaims empty chunks.
// Handles and bucket links still use a single dense index.
struct NodeSlab<T> {
    chunks: Vec<SlabChunk<T>>,
    reclaimed_chunks: Vec<u32>,
    append_chunk: Option<usize>,
    allocated_chunks: usize,
    empty_allocated_chunks: usize,
}

impl<T> NodeSlab<T> {
    fn new() -> Self {
        Self {
            chunks: Vec::new(),
            reclaimed_chunks: Vec::new(),
            append_chunk: None,
            allocated_chunks: 0,
            empty_allocated_chunks: 0,
        }
    }

    #[inline(always)]
    fn capacity(&self) -> usize {
        self.allocated_chunks * NODES_PER_CHUNK
    }

    #[inline(always)]
    fn get(&self, index: usize) -> Option<&Node<T>> {
        self.chunks.get(index / NODES_PER_CHUNK)?.nodes.get(index % NODES_PER_CHUNK)
    }

    #[inline(always)]
    fn push_live(&mut self, node: Node<T>) -> u32 {
        let ci = match self.append_chunk {
            Some(ci) if self.chunks[ci].nodes.len() < NODES_PER_CHUNK => ci,
            _ => {
                let ci = if let Some(reclaimed) = self.reclaimed_chunks.pop() {
                    let ci = reclaimed as usize;
                    self.chunks[ci].nodes.reserve_exact(NODES_PER_CHUNK);
                    ci
                } else {
                    let ci = self.chunks.len();
                    self.chunks.push(SlabChunk {
                        nodes: Vec::with_capacity(NODES_PER_CHUNK),
                        live: 0,
                    });
                    ci
                };
                self.allocated_chunks += 1;
                self.append_chunk = Some(ci);
                ci
            }
        };
        let chunk = &mut self.chunks[ci];
        let offset = chunk.nodes.len();
        let was_empty_allocated = offset > 0 && chunk.live == 0;
        chunk.nodes.push(node);
        chunk.live += 1;
        if was_empty_allocated {
            self.empty_allocated_chunks -= 1;
        }
        if chunk.nodes.len() == NODES_PER_CHUNK {
            self.append_chunk = None;
        }
        u32::try_from(ci * NODES_PER_CHUNK + offset).expect("timer slab index overflow")
    }

    #[inline(always)]
    fn mark_live(&mut self, index: usize) {
        let chunk = &mut self.chunks[index / NODES_PER_CHUNK];
        if chunk.live == 0 {
            self.empty_allocated_chunks -= 1;
        }
        chunk.live += 1;
    }

    #[inline(always)]
    fn mark_free(&mut self, index: usize) {
        let chunk = &mut self.chunks[index / NODES_PER_CHUNK];
        chunk.live -= 1;
        if chunk.live == 0 {
            self.empty_allocated_chunks += 1;
        }
    }
}

impl<T> Index<usize> for NodeSlab<T> {
    type Output = Node<T>;

    #[inline(always)]
    fn index(&self, index: usize) -> &Self::Output {
        &self.chunks[index / NODES_PER_CHUNK].nodes[index % NODES_PER_CHUNK]
    }
}

impl<T> IndexMut<usize> for NodeSlab<T> {
    #[inline(always)]
    fn index_mut(&mut self, index: usize) -> &mut Self::Output {
        &mut self.chunks[index / NODES_PER_CHUNK].nodes[index % NODES_PER_CHUNK]
    }
}

/// 4-level (64^4 = 16,777,216 ms ≈ 4.66 h) hierarchical timing wheel plus overflow list.
pub struct HierarchicalWheel<T> {
    origin: Option<Instant>,
    current_tick: u64,
    nodes: NodeSlab<T>,
    free: u32,
    order: u64,
    first_generation: u32,
    highest_generation: u32,
    len: usize,
    // Index of a live node with the earliest deadline, or NONE if unknown.
    // Concurrent shared readers may recompute the same index.
    earliest: AtomicU32,
    bitmaps: [u64; LEVELS],
    heads: [[u32; SLOTS]; LEVELS],
    tails: [[u32; SLOTS]; LEVELS],
    overflow_head: u32,
    overflow_tail: u32,
    overflow_min: AtomicU32,
    // Classify lazily when a query or cascade needs the bucket's order.
    // Shared readers can publish the same flags without changing any links.
    bucket_order: [[AtomicU8; SLOTS]; LEVELS],
    // Cached earliest node index per bucket (or NONE if unknown/empty).
    bucket_min: [[AtomicU32; SLOTS]; LEVELS],
}

impl<T> Default for HierarchicalWheel<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T> HierarchicalWheel<T> {
    pub fn new() -> Self {
        Self {
            origin: None,
            current_tick: 0,
            nodes: NodeSlab::new(),
            free: NONE,
            order: 0,
            first_generation: 1,
            highest_generation: 1,
            len: 0,
            earliest: AtomicU32::new(NONE),
            bitmaps: [0; LEVELS],
            heads: [[NONE; SLOTS]; LEVELS],
            tails: [[NONE; SLOTS]; LEVELS],
            overflow_head: NONE,
            overflow_tail: NONE,
            overflow_min: AtomicU32::new(NONE),
            bucket_order: [const { [const { AtomicU8::new(UNKNOWN_ORDER) }; SLOTS] }; LEVELS],
            bucket_min: [const { [const { AtomicU32::new(NONE) }; SLOTS] }; LEVELS],
        }
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.len
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    #[inline]
    pub fn slab_capacity(&self) -> usize {
        self.nodes.capacity()
    }

    #[inline(always)]
    fn tick_of(origin: Instant, at: Instant) -> u64 {
        let d = at.saturating_duration_since(origin);
        d.as_secs()
            .saturating_mul(1000)
            .saturating_add(u64::from(d.subsec_millis()))
    }

    #[inline]
    fn encode_bucket(level: usize, slot: usize) -> u16 {
        ((level * SLOTS) + slot) as u16
    }

    /// XOR-digit bucketing ensures every non-empty slot index in level `l` is `>= cur_digit`
    /// (`>` for `l > 0`), so `bitmaps[l].trailing_zeros()` always yields the earliest bucket
    /// without rotating bitmaps.
    #[inline]
    fn bucket_for(current_tick: u64, tick: u64) -> u16 {
        if tick <= current_tick {
            return Self::encode_bucket(0, (current_tick & 63) as usize);
        }
        let diff = current_tick ^ tick;
        if (diff >> 6) == 0 {
            Self::encode_bucket(0, (tick & 63) as usize)
        } else if (diff >> 12) == 0 {
            Self::encode_bucket(1, ((tick >> 6) & 63) as usize)
        } else if (diff >> 18) == 0 {
            Self::encode_bucket(2, ((tick >> 12) & 63) as usize)
        } else if (diff >> 24) == 0 {
            Self::encode_bucket(3, ((tick >> 18) & 63) as usize)
        } else if (diff >> 30) == 0 {
            Self::encode_bucket(4, ((tick >> 24) & 63) as usize)
        } else if (diff >> 36) == 0 {
            Self::encode_bucket(5, ((tick >> 30) & 63) as usize)
        } else {
            OVERFLOW_BUCKET
        }
    }

    fn bucket_tail(&self, bucket: u16) -> u32 {
        if bucket == OVERFLOW_BUCKET {
            self.overflow_tail
        } else {
            self.tails[bucket as usize / SLOTS][bucket as usize % SLOTS]
        }
    }

    fn link_node(&mut self, id: u32, bucket: u16) {
        let tail = self.bucket_tail(bucket);
        let node = &mut self.nodes[id as usize];
        node.bucket = bucket;
        node.prev = tail;
        node.next = NONE;
        let key = (node.at, node.order);
        self.append_to_bucket(id, bucket, tail, key);
    }

    fn append_to_bucket(&mut self, id: u32, bucket: u16, tail: u32, key: (Instant, u64)) {
        if bucket == OVERFLOW_BUCKET {
            if tail == NONE {
                self.overflow_head = id;
                *self.overflow_min.get_mut() = id;
            } else {
                self.nodes[tail as usize].next = id;
                let min_slot = self.overflow_min.get_mut();
                if *min_slot != NONE && key.0 < self.nodes[*min_slot as usize].at {
                    *min_slot = id;
                }
            }
            self.overflow_tail = id;
            return;
        }
        let level = (bucket as usize) / SLOTS;
        let slot = (bucket as usize) % SLOTS;
        let bit = 1u64 << slot;
        if tail == NONE {
            self.heads[level][slot] = id;
            self.bitmaps[level] |= bit;
            *self.bucket_order[level][slot].get_mut() = ASCENDING | DESCENDING;
            *self.bucket_min[level][slot].get_mut() = id;
        } else {
            let previous = &mut self.nodes[tail as usize];
            let flags = self.bucket_order[level][slot].get_mut();
            if *flags & (ASCENDING | DESCENDING) != 0 {
                *flags &= Self::pair_order((previous.at, previous.order), key);
            }
            previous.next = id;
            let min_slot = self.bucket_min[level][slot].get_mut();
            if *min_slot != NONE && key.0 < self.nodes[*min_slot as usize].at {
                *min_slot = id;
            }
        }
        self.tails[level][slot] = id;
    }

    fn pair_order(previous: (Instant, u64), next: (Instant, u64)) -> u8 {
        match previous.0.cmp(&next.0) {
            std::cmp::Ordering::Less => ASCENDING,
            std::cmp::Ordering::Greater => DESCENDING,
            std::cmp::Ordering::Equal if previous.1 <= next.1 => ASCENDING | DESCENDING,
            std::cmp::Ordering::Equal => 0,
        }
    }

    fn order_of_bucket(&self, level: usize, slot: usize) -> u8 {
        let cached = &self.bucket_order[level][slot];
        let flags = cached.load(Ordering::Relaxed);
        if flags != UNKNOWN_ORDER {
            return flags;
        }
        let first = &self.nodes[self.heads[level][slot] as usize];
        let mut previous = (first.at, first.order);
        let mut cursor = first.next;
        let mut order = ASCENDING | DESCENDING;
        while cursor != NONE && order != 0 {
            let node = &self.nodes[cursor as usize];
            let key = (node.at, node.order);
            order &= Self::pair_order(previous, key);
            previous = key;
            cursor = node.next;
        }
        cached.store(order, Ordering::Relaxed);
        order
    }

    fn unlink_node(&mut self, id: u32) {
        let (prev, next, bucket) = {
            let n = &self.nodes[id as usize];
            (n.prev, n.next, n.bucket)
        };
        if bucket == OVERFLOW_BUCKET {
            if prev != NONE {
                self.nodes[prev as usize].next = next;
            } else {
                self.overflow_head = next;
            }
            if next != NONE {
                self.nodes[next as usize].prev = prev;
            } else {
                self.overflow_tail = prev;
            }
            let min_slot = self.overflow_min.get_mut();
            if *min_slot == id {
                *min_slot = NONE;
            }
        } else {
            let level = (bucket as usize) / SLOTS;
            let slot = (bucket as usize) % SLOTS;
            if prev != NONE {
                self.nodes[prev as usize].next = next;
            } else {
                self.heads[level][slot] = next;
            }
            if next != NONE {
                self.nodes[next as usize].prev = prev;
            } else {
                self.tails[level][slot] = prev;
            }
            if self.heads[level][slot] == NONE {
                self.bitmaps[level] &= !(1u64 << slot);
                *self.bucket_min[level][slot].get_mut() = NONE;
            } else {
                let min_slot = self.bucket_min[level][slot].get_mut();
                if *min_slot == id {
                    *min_slot = NONE;
                }
            }
        }
    }

    fn ensure_l0_sorted(&mut self, slot: usize) {
        let order = self.order_of_bucket(0, slot);
        if order & ASCENDING != 0 {
            return;
        }
        if order & DESCENDING != 0 {
            self.reverse_deadline_groups(slot);
            *self.bucket_order[0][slot].get_mut() = ASCENDING;
            return;
        }
        let mut ids = Vec::new();
        let mut cur = self.heads[0][slot];
        while cur != NONE {
            ids.push(cur);
            cur = self.nodes[cur as usize].next;
        }
        if ids.len() > 1 {
            ids.sort_unstable_by(|&a, &b| {
                let na = &self.nodes[a as usize];
                let nb = &self.nodes[b as usize];
                (na.at, na.order).cmp(&(nb.at, nb.order))
            });
            for i in 0..ids.len() {
                let id = ids[i];
                self.nodes[id as usize].prev = if i == 0 { NONE } else { ids[i - 1] };
                self.nodes[id as usize].next = if i + 1 == ids.len() { NONE } else { ids[i + 1] };
            }
            self.heads[0][slot] = ids[0];
            self.tails[0][slot] = *ids.last().unwrap();
        }
        *self.bucket_order[0][slot].get_mut() = ASCENDING;
    }

    // Reverse the order of deadline groups while leaving each FIFO group intact.
    fn reverse_deadline_groups(&mut self, slot: usize) {
        let mut head = self.heads[0][slot];
        let mut sorted_head = NONE;
        while head != NONE {
            let at = self.nodes[head as usize].at;
            let mut tail = head;
            let mut next = self.nodes[tail as usize].next;
            while next != NONE && self.nodes[next as usize].at == at {
                tail = next;
                next = self.nodes[tail as usize].next;
            }
            if sorted_head == NONE {
                self.tails[0][slot] = tail;
            } else {
                self.nodes[sorted_head as usize].prev = tail;
            }
            self.nodes[tail as usize].next = sorted_head;
            sorted_head = head;
            head = next;
        }
        self.nodes[sorted_head as usize].prev = NONE;
        self.heads[0][slot] = sorted_head;
    }

    fn release_slot(&mut self, id: u32) -> T {
        let earliest = self.earliest.get_mut();
        if *earliest == id {
            *earliest = NONE;
        }
        let (payload, generation) = {
            let node = &mut self.nodes[id as usize];
            let generation = node.generation.checked_add(1).unwrap_or(1);
            node.generation = generation;
            node.next = self.free;
            (node.payload.take().unwrap(), generation)
        };
        self.highest_generation = self.highest_generation.max(generation);
        self.free = id;
        self.nodes.mark_free(id as usize);
        self.len -= 1;
        payload
    }

    fn release_idle_storage(&mut self) {
        if self.len == 0 {
            self.origin = None;
            self.current_tick = 0;
            self.bitmaps = [0; LEVELS];
            if self.nodes.capacity() >= 4096 {
                let generation = self.highest_generation.checked_add(1).unwrap_or(1);
                self.first_generation = generation;
                self.highest_generation = generation;
                self.nodes = NodeSlab::new();
                self.free = NONE;
                self.order = 0;
            }
            return;
        }
        // Reclaim completely empty slab chunks even while long-lived timers stay resident,
        // preserving every live TimerHandle without moving any live node.
        if self.nodes.empty_allocated_chunks >= 8
            && self.nodes.capacity() >= 4096
            && self.len * 4 <= self.nodes.capacity()
        {
            self.reclaim_empty_chunks();
        }
    }

    fn reclaim_empty_chunks(&mut self) {
        let Some(generation) = self.highest_generation.checked_add(1) else {
            return;
        };
        // Strip free-list entries belonging to empty chunks before freeing their backing Vecs.
        let mut new_free = NONE;
        let mut cur = self.free;
        while cur != NONE {
            let next = self.nodes[cur as usize].next;
            let ci = (cur as usize) / NODES_PER_CHUNK;
            if self.nodes.chunks[ci].live > 0 {
                self.nodes[cur as usize].next = new_free;
                new_free = cur;
            }
            cur = next;
        }
        self.free = new_free;

        for (ci, chunk) in self.nodes.chunks.iter_mut().enumerate() {
            if chunk.live == 0 && !chunk.nodes.is_empty() {
                chunk.nodes = Vec::new();
                self.nodes.allocated_chunks -= 1;
                self.nodes.empty_allocated_chunks -= 1;
                if self.nodes.append_chunk == Some(ci) {
                    self.nodes.append_chunk = None;
                }
                self.nodes.reclaimed_chunks.push(ci as u32);
            }
        }
        while self.nodes.chunks.last().is_some_and(|c| c.nodes.is_empty()) {
            self.nodes.chunks.pop();
        }
        let len = self.nodes.chunks.len();
        self.nodes.reclaimed_chunks.retain(|&ci| (ci as usize) < len);
        self.first_generation = generation;
        self.highest_generation = generation;
    }

    #[inline]
    pub fn insert(&mut self, at: Instant, payload: T) -> TimerHandle {
        let origin = *self.origin.get_or_insert_with(|| Instant::now().min(at));
        self.insert_with_origin(origin, at, payload)
    }

    #[inline]
    pub fn insert_with_now(&mut self, now: Instant, at: Instant, payload: T) -> TimerHandle {
        let origin = *self.origin.get_or_insert_with(|| now.min(at));
        self.insert_with_origin(origin, at, payload)
    }

    #[inline]
    fn insert_with_origin(&mut self, origin: Instant, at: Instant, payload: T) -> TimerHandle {
        let tick = Self::tick_of(origin, at);
        self.order = self.order.checked_add(1).expect("timer order exhausted");
        let order = self.order;
        let bucket = Self::bucket_for(self.current_tick, tick);
        let tail = self.bucket_tail(bucket);
        let (id, generation) = if self.free == NONE {
            let generation = self.first_generation;
            let id = self.nodes.push_live(Node {
                at,
                order,
                generation,
                prev: tail,
                next: NONE,
                bucket,
                payload: Some(payload),
            });
            assert_ne!(id, NONE, "timer slab exhausted");
            (id, generation)
        } else {
            let id = self.free;
            let generation = {
                let node = &mut self.nodes[id as usize];
                self.free = node.next;
                let generation = node.generation;
                node.at = at;
                node.order = order;
                node.prev = tail;
                node.next = NONE;
                node.bucket = bucket;
                node.payload = Some(payload);
                generation
            };
            self.nodes.mark_live(id as usize);
            (id, generation)
        };
        self.append_to_bucket(id, bucket, tail, (at, order));
        let earliest = self.earliest.get_mut();
        if self.len == 0 || (*earliest != NONE && at < self.nodes[*earliest as usize].at) {
            *earliest = id;
        }
        self.len += 1;
        TimerHandle(NonZeroU64::new(u64::from(generation) << 32 | u64::from(id)).unwrap())
    }

    pub fn remove(&mut self, handle: TimerHandle) -> Option<T> {
        let id = handle.0.get() as u32;
        let node = self.nodes.get(id as usize)?;
        if node.generation != (handle.0.get() >> 32) as u32 || node.payload.is_none() {
            return None;
        }
        self.unlink_node(id);
        let payload = self.release_slot(id);
        self.release_idle_storage();
        Some(payload)
    }

    pub fn next_due(&self) -> Option<Instant> {
        if self.len == 0 {
            return None;
        }
        let mut earliest = self.earliest.load(Ordering::Relaxed);
        if earliest == NONE {
            earliest = self.find_earliest();
            self.earliest.store(earliest, Ordering::Relaxed);
        }
        Some(self.nodes[earliest as usize].at)
    }

    fn find_earliest(&self) -> u32 {
        for level in 0..LEVELS {
            let bm = self.bitmaps[level];
            if bm != 0 {
                let slot = bm.trailing_zeros() as usize;
                let cached = self.bucket_min[level][slot].load(Ordering::Relaxed);
                if cached != NONE {
                    return cached;
                }
                let head = self.heads[level][slot];
                let order = self.order_of_bucket(level, slot);
                let best = if order & ASCENDING != 0 {
                    head
                } else if order & DESCENDING != 0 {
                    self.tails[level][slot]
                } else {
                    self.earliest_in_chain(head)
                };
                self.bucket_min[level][slot].store(best, Ordering::Relaxed);
                return best;
            }
        }
        let cached = self.overflow_min.load(Ordering::Relaxed);
        if cached != NONE {
            return cached;
        }
        let best = self.earliest_in_chain(self.overflow_head);
        self.overflow_min.store(best, Ordering::Relaxed);
        best
    }

    fn earliest_in_chain(&self, head: u32) -> u32 {
        let mut best = head;
        let mut cur = self.nodes[head as usize].next;
        while cur != NONE {
            if self.nodes[cur as usize].at < self.nodes[best as usize].at {
                best = cur;
            }
            cur = self.nodes[cur as usize].next;
        }
        best
    }

    fn cascade_level(&mut self, origin: Instant, level: usize, slot: usize) {
        let mut cur = self.heads[level][slot];
        let tail = self.tails[level][slot];
        let bit = 1u64 << slot;
        let order = self.order_of_bucket(level, slot);
        let prev_min = *self.bucket_min[level][slot].get_mut();
        self.heads[level][slot] = NONE;
        self.tails[level][slot] = NONE;
        self.bitmaps[level] &= !bit;
        *self.bucket_min[level][slot].get_mut() = NONE;
        // For a monotone chain, equal destinations for both endpoints imply
        // that every timer goes to that bucket. Keep the existing links.
        if order != 0 {
            let first_tick = Self::tick_of(origin, self.nodes[cur as usize].at);
            let last_tick = Self::tick_of(origin, self.nodes[tail as usize].at);
            let bucket = Self::bucket_for(self.current_tick, first_tick);
            let end_bucket = Self::bucket_for(self.current_tick, last_tick);
            let dest_level = bucket as usize / SLOTS;
            let dest_slot = bucket as usize % SLOTS;
            if bucket == end_bucket && dest_level < level && self.heads[dest_level][dest_slot] == NONE {
                self.heads[dest_level][dest_slot] = cur;
                self.tails[dest_level][dest_slot] = tail;
                let dest_bit = 1u64 << dest_slot;
                self.bitmaps[dest_level] |= dest_bit;
                *self.bucket_order[dest_level][dest_slot].get_mut() = order;
                *self.bucket_min[dest_level][dest_slot].get_mut() = prev_min;
                while cur != NONE {
                    let node = &mut self.nodes[cur as usize];
                    node.bucket = bucket;
                    cur = node.next;
                }
                return;
            }
        }
        while cur != NONE {
            let node = &self.nodes[cur as usize];
            let next = node.next;
            let tick = Self::tick_of(origin, node.at);
            let bucket = Self::bucket_for(self.current_tick, tick);
            self.link_node(cur, bucket);
            cur = next;
        }
    }

    fn rebucket_overflow(&mut self, origin: Instant) {
        let mut cur = self.overflow_head;
        self.overflow_head = NONE;
        self.overflow_tail = NONE;
        *self.overflow_min.get_mut() = NONE;
        while cur != NONE {
            let node = &self.nodes[cur as usize];
            let next = node.next;
            let tick = Self::tick_of(origin, node.at);
            let bucket = Self::bucket_for(self.current_tick, tick);
            self.link_node(cur, bucket);
            cur = next;
        }
    }

    pub fn expire_due(&mut self, now: Instant, limit: usize, out: &mut Vec<T>) -> usize {
        if self.len == 0 || limit == 0 {
            return 0;
        }
        let origin = self.origin.expect("non-empty wheel must have origin");
        let target_tick = Self::tick_of(origin, now);
        let start = out.len();

        while out.len() - start < limit && self.len > 0 {
            let bm0 = self.bitmaps[0];
            if bm0 != 0 {
                let slot = bm0.trailing_zeros() as usize;
                let slot_tick = (self.current_tick & !63) | (slot as u64);
                if slot_tick > target_tick {
                    self.current_tick = self.current_tick.max(target_tick);
                    break;
                }
                self.current_tick = self.current_tick.max(slot_tick);
                self.ensure_l0_sorted(slot);
                while out.len() - start < limit {
                    let head = self.heads[0][slot];
                    if head == NONE {
                        break;
                    }
                    if slot_tick == target_tick && self.nodes[head as usize].at > now {
                        self.current_tick = self.current_tick.max(target_tick);
                        self.release_idle_storage();
                        return out.len() - start;
                    }
                    // Expiry already knows the L0 bucket and removes its
                    // head. Cancellation still needs arbitrary unlinking.
                    let next = self.nodes[head as usize].next;
                    self.heads[0][slot] = next;
                    if next == NONE {
                        self.tails[0][slot] = NONE;
                        self.bitmaps[0] &= !(1u64 << slot);
                        *self.bucket_min[0][slot].get_mut() = NONE;
                    } else {
                        self.nodes[next as usize].prev = NONE;
                        // L0 slot is sorted ascending by ensure_l0_sorted, so next is the new min.
                        *self.bucket_min[0][slot].get_mut() = next;
                    }
                    let payload = self.release_slot(head);
                    out.push(payload);
                }
                continue;
            }

            let mut cascaded = false;
            for level in 1..LEVELS {
                let bm = self.bitmaps[level];
                if bm != 0 {
                    let slot = bm.trailing_zeros() as usize;
                    let level_mask = (1u64 << ((level + 1) * 6)) - 1;
                    let bucket_start = (self.current_tick & !level_mask) | ((slot as u64) << (level * 6));
                    if bucket_start > target_tick {
                        self.current_tick = self.current_tick.max(target_tick);
                        self.release_idle_storage();
                        return out.len() - start;
                    }
                    self.current_tick = self.current_tick.max(bucket_start);
                    self.cascade_level(origin, level, slot);
                    cascaded = true;
                    break;
                }
            }
            if cascaded {
                continue;
            }

            if self.overflow_head != NONE {
                // Instant order also orders the millisecond ticks. Convert
                // just the minimum deadline while scanning overflow.
                let earliest = self.earliest_in_chain(self.overflow_head);
                let min_tick = Self::tick_of(origin, self.nodes[earliest as usize].at);
                self.current_tick = self.current_tick.max(min_tick.min(target_tick));
                // Even a poll before the first deadline can put it within the
                // four wheel levels. Restore the bucket invariant before a
                // later insert or next_due can observe the new cursor.
                if Self::bucket_for(self.current_tick, min_tick) != OVERFLOW_BUCKET {
                    self.rebucket_overflow(origin);
                }
                if min_tick > target_tick {
                    break;
                }
            }
        }

        self.release_idle_storage();
        out.len() - start
    }

    pub fn drain_all(&mut self, out: &mut Vec<T>) {
        if self.len == 0 {
            return;
        }
        for level in 0..LEVELS {
            for slot in 0..SLOTS {
                let mut cur = self.heads[level][slot];
                self.heads[level][slot] = NONE;
                self.tails[level][slot] = NONE;
                *self.bucket_min[level][slot].get_mut() = NONE;
                while cur != NONE {
                    let next = self.nodes[cur as usize].next;
                    self.nodes[cur as usize].prev = NONE;
                    self.nodes[cur as usize].next = NONE;
                    out.push(self.release_slot(cur));
                    cur = next;
                }
            }
            self.bitmaps[level] = 0;
        }
        let mut cur = self.overflow_head;
        self.overflow_head = NONE;
        self.overflow_tail = NONE;
        *self.overflow_min.get_mut() = NONE;
        while cur != NONE {
            let next = self.nodes[cur as usize].next;
            self.nodes[cur as usize].prev = NONE;
            self.nodes[cur as usize].next = NONE;
            out.push(self.release_slot(cur));
            cur = next;
        }
        self.release_idle_storage();
    }

    pub fn clear(&mut self) {
        if self.len == 0 {
            return;
        }
        for level in 0..LEVELS {
            for slot in 0..SLOTS {
                let mut cur = self.heads[level][slot];
                self.heads[level][slot] = NONE;
                self.tails[level][slot] = NONE;
                *self.bucket_min[level][slot].get_mut() = NONE;
                while cur != NONE {
                    let next = self.nodes[cur as usize].next;
                    self.nodes[cur as usize].prev = NONE;
                    self.nodes[cur as usize].next = NONE;
                    drop(self.release_slot(cur));
                    cur = next;
                }
            }
            self.bitmaps[level] = 0;
        }
        let mut cur = self.overflow_head;
        self.overflow_head = NONE;
        self.overflow_tail = NONE;
        *self.overflow_min.get_mut() = NONE;
        while cur != NONE {
            let next = self.nodes[cur as usize].next;
            self.nodes[cur as usize].prev = NONE;
            self.nodes[cur as usize].next = NONE;
            drop(self.release_slot(cur));
            cur = next;
        }
        self.release_idle_storage();
    }

    pub fn compact_if_sparse(&mut self, mut rebind: impl FnMut(T, TimerHandle))
    where
        T: Copy,
    {
        if self.nodes.capacity() < 16_384 || self.len > self.nodes.capacity() / 4 || self.len == 0 {
            return;
        }
        let Some(generation) = self.highest_generation.checked_add(1) else {
            return;
        };
        let mut items: Vec<(Instant, u64, T)> = Vec::with_capacity(self.len);
        for level in 0..LEVELS {
            for slot in 0..SLOTS {
                let mut cur = self.heads[level][slot];
                while cur != NONE {
                    let n = &self.nodes[cur as usize];
                    items.push((n.at, n.order, n.payload.unwrap()));
                    cur = n.next;
                }
            }
        }
        let mut cur = self.overflow_head;
        while cur != NONE {
            let n = &self.nodes[cur as usize];
            items.push((n.at, n.order, n.payload.unwrap()));
            cur = n.next;
        }
        items.sort_unstable_by_key(|&(at, order, _)| (at, order));
        let mut compact = Self::new();
        compact.origin = self.origin;
        compact.current_tick = self.current_tick;
        compact.first_generation = generation;
        compact.highest_generation = generation;
        for (at, _, payload) in items {
            let h = compact.insert(at, payload);
            rebind(payload, h);
        }
        *self = compact;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn delay_zero_and_past_deadlines_never_wrap() {
        let origin = Instant::now();
        let mut w = HierarchicalWheel::new();
        let h0 = w.insert(origin, 10u64);
        assert_eq!(w.next_due(), Some(origin));
        let mut out = Vec::new();
        assert_eq!(w.expire_due(origin, 16, &mut out), 1);
        assert_eq!(out, [10]);
        assert_eq!(w.remove(h0), None);

        // Non-empty wheel with current_tick = 100ms, inserting past deadline clamps to L0 current slot.
        let future = origin + Duration::from_millis(100);
        w.insert(future, 100);
        out.clear();
        assert_eq!(w.expire_due(future, 16, &mut out), 1);

        let now2 = origin + Duration::from_millis(150);
        w.insert(now2 + Duration::from_secs(10), 200);
        out.clear();
        w.expire_due(now2, 16, &mut out);
        // Now origin is future (+100ms), current_tick is 50ms (=150ms), insert past deadline (120ms):
        w.insert(origin + Duration::from_millis(120), 300);
        assert_eq!(w.next_due(), Some(origin + Duration::from_millis(120)));
        assert_eq!(w.expire_due(now2, 16, &mut out), 1);
        assert_eq!(out, [300]);
    }

    #[test]
    fn four_levels_and_overflow_cascade_in_exact_order() {
        let origin = Instant::now();
        let mut w = HierarchicalWheel::new();
        let pts = [
            0u64,
            1,
            63,
            64,
            4095,
            4096,
            262_143,
            262_144,
            16_777_215,
            16_777_216,
            100_000_000,
        ];
        for &ms in pts.iter().rev() {
            w.insert(origin + Duration::from_millis(ms), ms);
        }
        assert_eq!(w.len(), pts.len());
        let mut out = Vec::new();
        for &ms in &pts {
            assert_eq!(w.next_due(), Some(origin + Duration::from_millis(ms)));
            out.clear();
            assert_eq!(w.expire_due(origin + Duration::from_millis(ms), 16, &mut out), 1);
            assert_eq!(out, [ms]);
        }
        assert!(w.is_empty());
        assert_eq!(w.next_due(), None);
    }

    #[test]
    fn stale_handles_and_compaction() {
        let origin = Instant::now();
        let mut w = HierarchicalWheel::new();
        let handles: Vec<_> = (0..65_536u64)
            .map(|i| w.insert(origin + Duration::from_millis(i % 16), i))
            .collect();
        for (i, &h) in handles.iter().enumerate() {
            if i % 512 != 0 {
                assert_eq!(w.remove(h), Some(i as u64));
                assert_eq!(w.remove(h), None);
            }
        }
        let mut rebound = 0usize;
        w.compact_if_sparse(|_, _| rebound += 1);
        assert_eq!(rebound, w.len());
        assert!(w.slab_capacity() < 1024);
        for &h in &handles {
            assert_eq!(w.remove(h), None);
        }
    }

    #[test]
    fn hundred_thousand_insert_cancel_expire_stress() {
        let origin = Instant::now();
        let mut w = HierarchicalWheel::new();
        const N: usize = 100_000;
        let mut handles = Vec::with_capacity(N);
        for i in 0..N {
            let ms = ((i as u64).wrapping_mul(2654435761)) % 300_000;
            handles.push((i as u64, w.insert(origin + Duration::from_millis(ms), i as u64)));
        }
        let mut removed = 0usize;
        for (i, &(_, h)) in handles.iter().enumerate() {
            if i % 3 == 0 {
                assert_eq!(w.remove(h), Some(i as u64));
                removed += 1;
            }
        }
        let expected_left = N - removed;
        assert_eq!(w.len(), expected_left);
        let mut out = Vec::with_capacity(1024);
        let mut fired = 0usize;
        while !w.is_empty() {
            out.clear();
            let n = w.expire_due(origin + Duration::from_millis(300_000), 1024, &mut out);
            assert!(n > 0);
            fired += n;
        }
        assert_eq!(fired, expected_left);
    }

    #[test]
    fn wheel_six_levels_long_timeout_24h_and_slab_shrink() {
        let mut w = HierarchicalWheel::new();
        let origin = Instant::now();
        // Deadlines well beyond the old 4-level 4.66h limit: 6h, 24h, 72h.
        let d_6h = origin + Duration::from_secs(6 * 3600);
        let d_24h = origin + Duration::from_secs(24 * 3600);
        let d_72h = origin + Duration::from_secs(72 * 3600);
        let _ = w.insert(d_72h, 72u64);
        let _ = w.insert(d_6h, 6u64);
        let _ = w.insert(d_24h, 24u64);
        let mut out = Vec::new();
        assert_eq!(w.expire_due(origin + Duration::from_secs(5 * 3600), 16, &mut out), 0);
        assert_eq!(w.expire_due(d_6h, 16, &mut out), 1);
        assert_eq!(out, vec![6]);
        out.clear();
        assert_eq!(w.expire_due(d_24h, 16, &mut out), 1);
        assert_eq!(out, vec![24]);
        out.clear();
        assert_eq!(w.expire_due(d_72h, 16, &mut out), 1);
        assert_eq!(out, vec![72]);
        assert!(w.is_empty());

        // Burst 20,000 timers then drain all -> node slab must shrink rather than pinning peak capacity.
        let base_t = d_72h + Duration::from_secs(1);
        let mut handles = Vec::with_capacity(20_000);
        for i in 0..20_000u64 {
            handles.push(w.insert(base_t + Duration::from_millis(10 + (i % 500)), i));
        }
        let peak_cap = w.nodes.capacity();
        assert!(peak_cap >= 20_000);
        let mut fired = 0usize;
        while !w.is_empty() {
            out.clear();
            fired += w.expire_due(base_t + Duration::from_secs(10), 1024, &mut out);
        }
        assert_eq!(fired, 20_000);
        assert!(
            w.nodes.capacity() < peak_cap,
            "node slab failed to shrink after burst: peak={peak_cap}, now={}",
            w.nodes.capacity()
        );
    }

    #[test]
    fn wheel_reclaims_empty_chunks_while_long_horizon_timer_stays_live() {
        let mut w = HierarchicalWheel::new();
        let origin = Instant::now();
        // Pin one 72h timer in chunk 0.
        let h_head = w.insert(origin + Duration::from_secs(72 * 3600), 999_001u64);
        // Burst 20,000 short timers across ~79 chunks.
        let mut burst_handles = Vec::with_capacity(20_000);
        for i in 0..20_000u64 {
            burst_handles.push(w.insert(origin + Duration::from_millis(10 + (i % 500)), i));
        }
        // Pin another 72h timer at the tail chunk so trailing pop alone cannot reclaim middle chunks.
        let h_tail = w.insert(origin + Duration::from_secs(72 * 3600), 999_002u64);
        let peak_cap = w.slab_capacity();
        assert!(peak_cap >= 20_000);

        // Drain all 20,000 short timers while both 72h timers stay resident (wheel is NOT empty!).
        let mut out = Vec::new();
        let mut fired = 0usize;
        let drain_at = origin + Duration::from_secs(10);
        while let Some(due) = w.next_due() {
            if due > drain_at {
                break;
            }
            out.clear();
            fired += w.expire_due(drain_at, 1024, &mut out);
        }
        assert_eq!(fired, 20_000);
        assert_eq!(w.len(), 2);
        // Only the 2 chunks holding h_head and h_tail should remain allocated (<= 512 slots).
        assert!(
            w.slab_capacity() <= 512,
            "sparse middle chunks were not reclaimed while live timers remained: peak={peak_cap}, now={}",
            w.slab_capacity()
        );
        // All stale handles from the reclaimed chunks must safely return None.
        for &h in burst_handles.iter().step_by(37) {
            assert_eq!(w.remove(h), None);
        }

        // Re-burst 10,000 new timers (reusing reclaimed middle chunk slots) and verify
        // generation monotonicity prevents stale handles from cancelling new timers.
        let mut new_handles = Vec::with_capacity(10_000);
        for i in 0..10_000u64 {
            new_handles.push(w.insert(origin + Duration::from_secs(60 + (i % 60)), 500_000 + i));
        }
        for &h in burst_handles.iter().step_by(37) {
            assert_eq!(w.remove(h), None);
        }
        assert_eq!(w.len(), 10_002);

        // Both original 72h handles must still be intact and removable/expirable.
        assert_eq!(w.remove(h_head), Some(999_001));
        assert_eq!(w.remove(h_tail), Some(999_002));
        assert_eq!(w.len(), 10_000);
        // Clean up the remaining 10,000 timers.
        let mut drained2 = 0usize;
        while !w.is_empty() {
            out.clear();
            drained2 += w.expire_due(origin + Duration::from_secs(200), 1024, &mut out);
        }
        assert_eq!(drained2, 10_000);
        assert_eq!(w.slab_capacity(), 0);
    }
}
