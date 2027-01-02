//! Six-level 64-slot bitmap hierarchical timing wheel with intrusive doubly-linked
//! buckets, 24-byte header compact generational slab slots, in-place rescheduling,
//! and exact sub-millisecond `Instant` + FIFO ordering.

use std::mem::MaybeUninit;
use std::num::NonZeroU64;
use std::ops::{Index, IndexMut};
use std::sync::atomic::{AtomicU32, AtomicU8, Ordering};
use std::time::{Duration, Instant};

const LEVELS: usize = 6;
const SLOTS: usize = 64;
const NONE: u32 = u32::MAX;
const NONE_LOCAL: u16 = u16::MAX;
const OVERFLOW_BUCKET: u16 = (LEVELS * SLOTS) as u16;
const FREE_BUCKET: u16 = u16::MAX;
const NODES_PER_CHUNK: usize = 256;
const RECLAIM_CHUNK_BUDGET: usize = 128;
const CHUNK_LIST_NONE: u8 = 0;
const CHUNK_LIST_PARTIAL: u8 = 1;
const CHUNK_LIST_EMPTY: u8 = 2;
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

    #[inline]
    pub fn slot_index(self) -> u32 {
        self.0.get() as u32
    }

    #[inline]
    pub fn generation(self) -> u32 {
        (self.0.get() >> 32) as u32
    }
}

/// Compact 24-byte wheel node header + zero-discriminant `MaybeUninit<T>` payload.
/// - `Node<[u32; 2]>` (`RecvWait`) == 32 Bytes (2 nodes per 64B cache line, 32 MiB per 1M timers)
/// - `Node<[u64; 9]>` (`BizTimer` = 8B target + 64B `Envelope`) == 96 Bytes
#[repr(C)]
struct Node<T> {
    at_ns: i64,
    generation: u32,
    prev: u32,
    next: u32,
    bucket: u16,
    _pad: u16,
    payload: MaybeUninit<T>,
}

const _: () = assert!(std::mem::size_of::<Node<[u32; 2]>>() == 32);
const _: () = assert!(std::mem::size_of::<Node<u64>>() == 32);
const _: () = assert!(std::mem::size_of::<Node<[u64; 9]>>() == 96);

impl<T> Node<T> {
    #[inline(always)]
    fn is_occupied(&self) -> bool {
        self.bucket != FREE_BUCKET
    }
}

struct SlabChunk<T> {
    nodes: Vec<Node<T>>,
    prev_link: u32,
    next_link: u32,
    live: u16,
    free_head: u16,
    list_kind: u8,
}

impl<T> Drop for SlabChunk<T> {
    fn drop(&mut self) {
        if std::mem::needs_drop::<T>() && self.live > 0 {
            for node in &mut self.nodes {
                if node.is_occupied() {
                    node.bucket = FREE_BUCKET;
                    // SAFETY: `is_occupied()` holds iff `payload` is initialized and unconsumed.
                    unsafe { node.payload.assume_init_drop() };
                }
            }
            self.live = 0;
        }
    }
}

// Keep live nodes in place when the slab grows or reclaims empty chunks.
// Each chunk owns its own local free list (node.next stores local offset 0..256 or NONE_LOCAL),
// and chunks with free slots or zero live nodes are tracked in O(1) intrusive doubly-linked lists.
struct NodeSlab<T> {
    chunks: Vec<SlabChunk<T>>,
    reclaimed_chunks: Vec<u32>,
    append_chunk: Option<usize>,
    partial_head: u32,
    empty_head: u32,
    allocated_chunks: usize,
    empty_allocated_chunks: usize,
}

impl<T> NodeSlab<T> {
    fn new() -> Self {
        Self {
            chunks: Vec::new(),
            reclaimed_chunks: Vec::new(),
            append_chunk: None,
            partial_head: NONE,
            empty_head: NONE,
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
    fn link_chunk(&mut self, ci: usize, kind: u8) {
        let head = match kind {
            CHUNK_LIST_PARTIAL => &mut self.partial_head,
            CHUNK_LIST_EMPTY => &mut self.empty_head,
            _ => unreachable!(),
        };
        let old_head = *head;
        *head = ci as u32;
        if old_head != NONE {
            self.chunks[old_head as usize].prev_link = ci as u32;
        }
        let chunk = &mut self.chunks[ci];
        chunk.prev_link = NONE;
        chunk.next_link = old_head;
        chunk.list_kind = kind;
    }

    #[inline(always)]
    fn unlink_chunk(&mut self, ci: usize) {
        let (prev, next, kind) = {
            let c = &mut self.chunks[ci];
            let res = (c.prev_link, c.next_link, c.list_kind);
            c.prev_link = NONE;
            c.next_link = NONE;
            c.list_kind = CHUNK_LIST_NONE;
            res
        };
        if prev != NONE {
            self.chunks[prev as usize].next_link = next;
        } else {
            match kind {
                CHUNK_LIST_PARTIAL => self.partial_head = next,
                CHUNK_LIST_EMPTY => self.empty_head = next,
                _ => {}
            }
        }
        if next != NONE {
            self.chunks[next as usize].prev_link = prev;
        }
    }

    /// Allocate a slot in O(1): prefer a partial chunk (L1 locality), then a cached empty chunk,
    /// and finally append into `append_chunk` (or materialize a reclaimed / new chunk).
    #[inline(always)]
    fn alloc_slot(
        &mut self,
        first_generation: u32,
        at_ns: i64,
        prev: u32,
        bucket: u16,
        payload: T,
    ) -> (u32, u32) {
        debug_assert_ne!(bucket, FREE_BUCKET);
        if self.partial_head != NONE {
            let ci = self.partial_head as usize;
            let (offset, generation, became_full) = {
                let chunk = &mut self.chunks[ci];
                let offset = chunk.free_head as usize;
                let node = &mut chunk.nodes[offset];
                debug_assert!(!node.is_occupied());
                chunk.free_head = node.next as u16;
                chunk.live += 1;
                let generation = node.generation;
                node.at_ns = at_ns;
                node.prev = prev;
                node.next = NONE;
                node.bucket = bucket;
                node.payload.write(payload);
                (offset, generation, chunk.free_head == NONE_LOCAL)
            };
            if became_full {
                self.unlink_chunk(ci);
            }
            return ((ci * NODES_PER_CHUNK + offset) as u32, generation);
        }
        if self.empty_head != NONE {
            let ci = self.empty_head as usize;
            self.unlink_chunk(ci);
            self.empty_allocated_chunks -= 1;
            let (offset, generation, has_more_free) = {
                let chunk = &mut self.chunks[ci];
                let offset = chunk.free_head as usize;
                let node = &mut chunk.nodes[offset];
                debug_assert!(!node.is_occupied());
                chunk.free_head = node.next as u16;
                chunk.live = 1;
                let generation = node.generation;
                node.at_ns = at_ns;
                node.prev = prev;
                node.next = NONE;
                node.bucket = bucket;
                node.payload.write(payload);
                (offset, generation, chunk.free_head != NONE_LOCAL)
            };
            if has_more_free {
                self.link_chunk(ci, CHUNK_LIST_PARTIAL);
            }
            return ((ci * NODES_PER_CHUNK + offset) as u32, generation);
        }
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
                        prev_link: NONE,
                        next_link: NONE,
                        live: 0,
                        free_head: NONE_LOCAL,
                        list_kind: CHUNK_LIST_NONE,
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
        chunk.nodes.push(Node {
            at_ns,
            generation: first_generation,
            prev,
            next: NONE,
            bucket,
            _pad: 0,
            payload: MaybeUninit::new(payload),
        });
        chunk.live += 1;
        if chunk.nodes.len() == NODES_PER_CHUNK {
            self.append_chunk = None;
        }
        let id = u32::try_from(ci * NODES_PER_CHUNK + offset).expect("timer slab index overflow");
        assert_ne!(id, NONE, "timer slab exhausted");
        (id, first_generation)
    }

    #[inline(always)]
    fn free_slot(&mut self, id: u32) -> (T, u32) {
        let ci = (id as usize) / NODES_PER_CHUNK;
        let offset = (id as usize) % NODES_PER_CHUNK;
        let (payload, generation, live, list_kind) = {
            let chunk = &mut self.chunks[ci];
            let node = &mut chunk.nodes[offset];
            debug_assert!(node.is_occupied());
            let generation = node.generation.wrapping_add(2) | 1;
            node.generation = generation;
            node.bucket = FREE_BUCKET;
            node.next = u32::from(chunk.free_head);
            chunk.free_head = offset as u16;
            chunk.live -= 1;
            // SAFETY: `node` was occupied and we just marked `bucket = FREE_BUCKET`.
            let payload = unsafe { node.payload.assume_init_read() };
            (payload, generation, chunk.live, chunk.list_kind)
        };
        if live == 0 {
            if list_kind == CHUNK_LIST_PARTIAL {
                self.unlink_chunk(ci);
            }
            self.link_chunk(ci, CHUNK_LIST_EMPTY);
            self.empty_allocated_chunks += 1;
        } else if list_kind == CHUNK_LIST_NONE {
            self.link_chunk(ci, CHUNK_LIST_PARTIAL);
        }
        (payload, generation)
    }

    /// Reclaim up to `budget` completely empty chunks in O(reclaimed) time without scanning
    /// live chunks or any global free list, then trim trailing empty chunk slots with hysteresis.
    fn reclaim_empty_chunks(&mut self, budget: usize) -> usize {
        let mut reclaimed = 0usize;
        while reclaimed < budget && self.empty_head != NONE {
            let ci = self.empty_head as usize;
            self.unlink_chunk(ci);
            let chunk = &mut self.chunks[ci];
            debug_assert_eq!(chunk.live, 0);
            chunk.nodes = Vec::new();
            chunk.free_head = NONE_LOCAL;
            self.allocated_chunks -= 1;
            self.empty_allocated_chunks -= 1;
            if self.append_chunk == Some(ci) {
                self.append_chunk = None;
            }
            self.reclaimed_chunks.push(ci as u32);
            reclaimed += 1;
        }
        let mut popped_tail = false;
        while self.chunks.last().is_some_and(|c| c.nodes.is_empty()) {
            self.chunks.pop();
            popped_tail = true;
        }
        if popped_tail {
            let len = self.chunks.len();
            self.reclaimed_chunks.retain(|&ci| (ci as usize) < len);
            if self.chunks.capacity() >= 1024 && len * 4 <= self.chunks.capacity() {
                self.chunks.shrink_to(len.max(64));
            }
            if self.reclaimed_chunks.capacity() >= 1024
                && self.reclaimed_chunks.len() * 4 <= self.reclaimed_chunks.capacity()
            {
                let target = self.reclaimed_chunks.len().max(64);
                self.reclaimed_chunks.shrink_to(target);
            }
        }
        reclaimed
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

/// 6-level (64^6 = 68,719,476,736 ms ≈ 2.18 y) hierarchical timing wheel plus overflow list.
pub struct HierarchicalWheel<T> {
    origin: Option<Instant>,
    current_tick: u64,
    nodes: NodeSlab<T>,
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
    fn offset_ns(origin: Instant, at: Instant) -> i64 {
        if at >= origin {
            let d = at.duration_since(origin);
            i64::try_from(d.as_nanos()).unwrap_or(i64::MAX)
        } else {
            let d = origin.duration_since(at);
            -i64::try_from(d.as_nanos()).unwrap_or(i64::MAX)
        }
    }

    #[inline(always)]
    fn instant_of(origin: Instant, at_ns: i64) -> Instant {
        if at_ns >= 0 {
            origin + Duration::from_nanos(at_ns as u64)
        } else {
            origin
                .checked_sub(Duration::from_nanos(at_ns.unsigned_abs()))
                .unwrap_or(origin)
        }
    }

    #[inline(always)]
    fn tick_of_ns(at_ns: i64) -> u64 {
        if at_ns <= 0 {
            0
        } else {
            (at_ns as u64) / 1_000_000
        }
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
        let at_ns = {
            let node = &mut self.nodes[id as usize];
            node.bucket = bucket;
            node.prev = tail;
            node.next = NONE;
            node.at_ns
        };
        self.append_to_bucket(id, bucket, tail, at_ns);
    }

    fn append_to_bucket(&mut self, id: u32, bucket: u16, tail: u32, at_ns: i64) {
        if bucket == OVERFLOW_BUCKET {
            if tail == NONE {
                self.overflow_head = id;
                *self.overflow_min.get_mut() = id;
            } else {
                self.nodes[tail as usize].next = id;
                let min_slot = self.overflow_min.get_mut();
                if *min_slot != NONE && at_ns < self.nodes[*min_slot as usize].at_ns {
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
            let prev_ns = {
                let previous = &mut self.nodes[tail as usize];
                previous.next = id;
                previous.at_ns
            };
            let flags = self.bucket_order[level][slot].get_mut();
            if *flags & (ASCENDING | DESCENDING) != 0 {
                *flags &= Self::pair_order(prev_ns, at_ns);
            }
            let min_slot = self.bucket_min[level][slot].get_mut();
            if *min_slot != NONE && at_ns < self.nodes[*min_slot as usize].at_ns {
                *min_slot = id;
            }
        }
        self.tails[level][slot] = id;
    }

    #[inline(always)]
    fn pair_order(prev_ns: i64, next_ns: i64) -> u8 {
        match prev_ns.cmp(&next_ns) {
            std::cmp::Ordering::Less => ASCENDING,
            std::cmp::Ordering::Greater => DESCENDING,
            // Tail-append inherently preserves insertion FIFO order across equal deadlines.
            std::cmp::Ordering::Equal => ASCENDING | DESCENDING,
        }
    }

    fn order_of_bucket(&self, level: usize, slot: usize) -> u8 {
        let cached = &self.bucket_order[level][slot];
        let flags = cached.load(Ordering::Relaxed);
        if flags != UNKNOWN_ORDER {
            return flags;
        }
        let first = &self.nodes[self.heads[level][slot] as usize];
        let mut prev_ns = first.at_ns;
        let mut cursor = first.next;
        let mut order = ASCENDING | DESCENDING;
        while cursor != NONE && order != 0 {
            let node = &self.nodes[cursor as usize];
            order &= Self::pair_order(prev_ns, node.at_ns);
            prev_ns = node.at_ns;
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
            // Stable sort preserves exact FIFO insertion order across equal `at_ns` deadlines
            // without storing an extra 8-byte `order: u64` field in every Node.
            ids.sort_by_key(|&a| self.nodes[a as usize].at_ns);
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
            let at_ns = self.nodes[head as usize].at_ns;
            let mut tail = head;
            let mut next = self.nodes[tail as usize].next;
            while next != NONE && self.nodes[next as usize].at_ns == at_ns {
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
        let (payload, generation) = self.nodes.free_slot(id);
        self.highest_generation = self.highest_generation.max(generation);
        self.len -= 1;
        payload
    }

    fn release_idle_storage(&mut self) {
        if self.len == 0 {
            self.origin = None;
            self.current_tick = 0;
            self.bitmaps = [0; LEVELS];
            if self.nodes.capacity() >= 4096 {
                let generation = self.highest_generation.wrapping_add(2) | 1;
                self.first_generation = generation;
                self.highest_generation = generation;
                self.nodes = NodeSlab::new();
            }
            return;
        }
        // Reclaim completely empty slab chunks in O(reclaimed) even while long-lived timers
        // stay resident, preserving every live TimerHandle without moving any live node.
        if self.nodes.empty_allocated_chunks >= 8
            && self.nodes.capacity() >= 4096
            && self.len * 4 <= self.nodes.capacity()
        {
            self.reclaim_empty_chunks();
        }
    }

    fn reclaim_empty_chunks(&mut self) {
        let generation = self.highest_generation.wrapping_add(2) | 1;
        if self.nodes.reclaim_empty_chunks(RECLAIM_CHUNK_BUDGET) > 0 {
            self.first_generation = generation;
            self.highest_generation = generation;
        }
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
        let at_ns = Self::offset_ns(origin, at);
        let tick = Self::tick_of_ns(at_ns);
        let bucket = Self::bucket_for(self.current_tick, tick);
        let tail = self.bucket_tail(bucket);
        let (id, generation) =
            self.nodes
                .alloc_slot(self.first_generation, at_ns, tail, bucket, payload);
        self.append_to_bucket(id, bucket, tail, at_ns);
        let earliest = self.earliest.get_mut();
        if self.len == 0 || (*earliest != NONE && at_ns < self.nodes[*earliest as usize].at_ns) {
            *earliest = id;
        }
        self.len += 1;
        TimerHandle(NonZeroU64::new(u64::from(generation) << 32 | u64::from(id)).unwrap())
    }

    /// Reschedule a live timer slot in place (`O(1)`, zero allocation, preserving `handle`).
    /// Returns `true` if `handle` was still live and relinked to `new_at`; returns `false`
    /// if `handle` had already fired or been cancelled.
    #[inline]
    pub fn reschedule_in_place(
        &mut self,
        handle: TimerHandle,
        new_at: Instant,
        update: impl FnOnce(&mut T),
    ) -> bool {
        let id = handle.slot_index();
        let expected_gen = handle.generation();
        let Some(origin) = self.origin else {
            return false;
        };
        let Some(node) = self.nodes.get(id as usize) else {
            return false;
        };
        if node.generation != expected_gen || !node.is_occupied() {
            return false;
        }
        let old_bucket = node.bucket;
        let old_prev = node.prev;
        let old_next = node.next;
        let new_at_ns = Self::offset_ns(origin, new_at);
        let new_tick = Self::tick_of_ns(new_at_ns);
        let new_bucket = Self::bucket_for(self.current_tick, new_tick);

        if new_bucket == old_bucket
            && new_bucket != OVERFLOW_BUCKET
            && (new_bucket as usize) >= SLOTS
        {
            let level = (new_bucket as usize) / SLOTS;
            let slot = (new_bucket as usize) % SLOTS;
            {
                let node_mut = &mut self.nodes[id as usize];
                node_mut.at_ns = new_at_ns;
                update(unsafe { node_mut.payload.assume_init_mut() });
            }
            *self.bucket_order[level][slot].get_mut() = UNKNOWN_ORDER;
            let min_slot = self.bucket_min[level][slot].get_mut();
            if *min_slot == id {
                if old_prev != NONE || old_next != NONE {
                    *min_slot = NONE;
                }
            } else if *min_slot != NONE && new_at_ns < self.nodes[*min_slot as usize].at_ns {
                *min_slot = id;
            }
            let earliest = self.earliest.get_mut();
            if *earliest == id {
                if self.len > 1 {
                    *earliest = NONE;
                }
            } else if *earliest != NONE && new_at_ns < self.nodes[*earliest as usize].at_ns {
                *earliest = id;
            }
            return true;
        }

        self.unlink_node(id);
        let tail = self.bucket_tail(new_bucket);
        {
            let node = &mut self.nodes[id as usize];
            node.at_ns = new_at_ns;
            node.bucket = new_bucket;
            node.prev = tail;
            node.next = NONE;
            // SAFETY: verified `node.is_occupied()` above.
            update(unsafe { node.payload.assume_init_mut() });
        }
        self.append_to_bucket(id, new_bucket, tail, new_at_ns);

        let earliest = self.earliest.get_mut();
        if *earliest == id {
            if self.len == 1 {
                *earliest = id;
            } else {
                *earliest = NONE;
            }
        } else if *earliest != NONE && new_at_ns < self.nodes[*earliest as usize].at_ns {
            *earliest = id;
        }
        true
    }

    pub fn remove(&mut self, handle: TimerHandle) -> Option<T> {
        let id = handle.slot_index();
        let node = self.nodes.get(id as usize)?;
        if node.generation != handle.generation() || !node.is_occupied() {
            return None;
        }
        self.unlink_node(id);
        let payload = self.release_slot(id);
        self.release_idle_storage();
        Some(payload)
    }

    /// Remove a live slot by raw 32-bit slot index without generation matching
    /// (used exclusively by single-owner `recv_wheel` `remote_cancels` where each
    /// Actor PCB owns at most one exclusive `recv_wheel` slot until drained).
    #[inline]
    pub fn remove_by_slot(&mut self, id: u32) -> Option<T> {
        let node = self.nodes.get(id as usize)?;
        if !node.is_occupied() {
            return None;
        }
        self.unlink_node(id);
        let payload = self.release_slot(id);
        self.release_idle_storage();
        Some(payload)
    }

    /// Remove a live slot matching its 32-bit `id` and low 20 generation bits
    /// (used by 64-bit `TimerRef` `[worker:12 | gen_low20:20 | slot:32]`).
    #[inline]
    pub fn remove_low20(&mut self, id: u32, gen_low20: u32) -> Option<T> {
        let node = self.nodes.get(id as usize)?;
        if (node.generation & 0x000F_FFFF) != (gen_low20 & 0x000F_FFFF) || !node.is_occupied() {
            return None;
        }
        self.unlink_node(id);
        let payload = self.release_slot(id);
        self.release_idle_storage();
        Some(payload)
    }

    /// Remove a live slot matching its 24-bit `id` and 30-bit odd generation
    /// (used by 64-bit `TimerRef` `[worker:10 | odd_gen:30 | slot:24]`).
    #[inline]
    pub fn remove_gen30(&mut self, id: u32, odd_gen30: u32) -> Option<T> {
        let node = self.nodes.get(id as usize)?;
        if (node.generation & 0x3FFF_FFFF) != (odd_gen30 & 0x3FFF_FFFF) || !node.is_occupied() {
            return None;
        }
        self.unlink_node(id);
        let payload = self.release_slot(id);
        self.release_idle_storage();
        Some(payload)
    }

    /// Read the remaining milliseconds of a live slot matching its 24-bit `id`
    /// and 30-bit odd generation without unlinking or mutating the timer.
    #[inline]
    pub fn remaining_ms_gen30(&self, id: u32, odd_gen30: u32, now: Instant) -> Option<u64> {
        let origin = self.origin?;
        let node = self.nodes.get(id as usize)?;
        if (node.generation & 0x3FFF_FFFF) != (odd_gen30 & 0x3FFF_FFFF) || !node.is_occupied() {
            return None;
        }
        let due = Self::instant_of(origin, node.at_ns);
        Some(due.saturating_duration_since(now).as_millis() as u64)
    }

    pub fn next_due(&self) -> Option<Instant> {
        if self.len == 0 {
            return None;
        }
        let origin = self.origin.expect("non-empty wheel must have origin");
        let mut earliest = self.earliest.load(Ordering::Relaxed);
        if earliest == NONE {
            earliest = self.find_earliest();
            self.earliest.store(earliest, Ordering::Relaxed);
        }
        Some(Self::instant_of(origin, self.nodes[earliest as usize].at_ns))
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
        let mut best_ns = self.nodes[head as usize].at_ns;
        let mut cur = self.nodes[head as usize].next;
        while cur != NONE {
            let cur_ns = self.nodes[cur as usize].at_ns;
            if cur_ns < best_ns {
                best = cur;
                best_ns = cur_ns;
            }
            cur = self.nodes[cur as usize].next;
        }
        best
    }

    fn cascade_level(&mut self, level: usize, slot: usize) {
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
            let first_tick = Self::tick_of_ns(self.nodes[cur as usize].at_ns);
            let last_tick = Self::tick_of_ns(self.nodes[tail as usize].at_ns);
            let bucket = Self::bucket_for(self.current_tick, first_tick);
            let end_bucket = Self::bucket_for(self.current_tick, last_tick);
            let dest_level = bucket as usize / SLOTS;
            let dest_slot = bucket as usize % SLOTS;
            if bucket == end_bucket
                && dest_level < level
                && self.heads[dest_level][dest_slot] == NONE
            {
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
            let tick = Self::tick_of_ns(node.at_ns);
            let bucket = Self::bucket_for(self.current_tick, tick);
            self.link_node(cur, bucket);
            cur = next;
        }
    }

    fn rebucket_overflow(&mut self) {
        let mut cur = self.overflow_head;
        self.overflow_head = NONE;
        self.overflow_tail = NONE;
        *self.overflow_min.get_mut() = NONE;
        while cur != NONE {
            let node = &self.nodes[cur as usize];
            let next = node.next;
            let tick = Self::tick_of_ns(node.at_ns);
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
        let now_ns = Self::offset_ns(origin, now);
        let target_tick = Self::tick_of_ns(now_ns);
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
                    if slot_tick == target_tick && self.nodes[head as usize].at_ns > now_ns {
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
                    let bucket_start =
                        (self.current_tick & !level_mask) | ((slot as u64) << (level * 6));
                    if bucket_start > target_tick {
                        self.current_tick = self.current_tick.max(target_tick);
                        self.release_idle_storage();
                        return out.len() - start;
                    }
                    self.current_tick = self.current_tick.max(bucket_start);
                    self.cascade_level(level, slot);
                    cascaded = true;
                    break;
                }
            }
            if cascaded {
                continue;
            }

            if self.overflow_head != NONE {
                let earliest = self.earliest_in_chain(self.overflow_head);
                let min_tick = Self::tick_of_ns(self.nodes[earliest as usize].at_ns);
                self.current_tick = self.current_tick.max(min_tick.min(target_tick));
                if Self::bucket_for(self.current_tick, min_tick) != OVERFLOW_BUCKET {
                    self.rebucket_overflow();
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
        if self.nodes.capacity() < 16_384 || self.len > self.nodes.capacity() / 4 || self.len == 0
        {
            return;
        }
        let generation = self.highest_generation.wrapping_add(2) | 1;
        let origin = self.origin.expect("non-empty wheel must have origin");
        let mut items: Vec<(i64, T)> = Vec::with_capacity(self.len);
        for level in 0..LEVELS {
            for slot in 0..SLOTS {
                let mut cur = self.heads[level][slot];
                while cur != NONE {
                    let n = &self.nodes[cur as usize];
                    debug_assert!(n.is_occupied());
                    items.push((n.at_ns, unsafe { n.payload.assume_init_read() }));
                    cur = n.next;
                }
            }
        }
        let mut cur = self.overflow_head;
        while cur != NONE {
            let n = &self.nodes[cur as usize];
            debug_assert!(n.is_occupied());
            items.push((n.at_ns, unsafe { n.payload.assume_init_read() }));
            cur = n.next;
        }
        // Stable sort preserves FIFO across equal `at_ns`.
        items.sort_by_key(|&(at_ns, _)| at_ns);
        let mut compact = Self::new();
        compact.origin = Some(origin);
        compact.current_tick = self.current_tick;
        compact.first_generation = generation;
        compact.highest_generation = generation;
        for (at_ns, payload) in items {
            let at = Self::instant_of(origin, at_ns);
            let h = compact.insert_with_origin(origin, at, payload);
            rebind(payload, h);
        }
        *self = compact;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
    use std::sync::Arc;

    #[test]
    fn node_sizes_match_c1m_spec() {
        #[repr(C)]
        #[derive(Copy, Clone)]
        struct RecvWait {
            slot: u32,
            epoch: u32,
        }
        #[repr(C, align(8))]
        struct Envelope64([u8; 64]);
        #[repr(C)]
        struct BizTimer {
            target_pid: u64,
            env: Envelope64,
        }
        assert_eq!(std::mem::size_of::<Node<RecvWait>>(), 32);
        assert_eq!(std::mem::size_of::<Node<BizTimer>>(), 96);
    }

    #[test]
    fn drop_releases_live_non_copy_payloads_without_double_dropping_free_slots() {
        struct DropTrack(Arc<AtomicUsize>);
        impl Drop for DropTrack {
            fn drop(&mut self) {
                self.0.fetch_add(1, AtomicOrdering::AcqRel);
            }
        }
        let drops = Arc::new(AtomicUsize::new(0));
        let origin = Instant::now();
        {
            let mut w = HierarchicalWheel::new();
            let mut handles = Vec::new();
            for i in 0..600u64 {
                handles.push(w.insert(
                    origin + Duration::from_millis(10 + i),
                    DropTrack(Arc::clone(&drops)),
                ));
            }
            for &h in handles.iter().step_by(3) {
                assert!(w.remove(h).is_some());
            }
            assert_eq!(drops.load(AtomicOrdering::Acquire), 200);
            let mut out = Vec::new();
            assert_eq!(
                w.expire_due(origin + Duration::from_millis(100), 64, &mut out),
                60
            );
            drop(out);
            assert_eq!(drops.load(AtomicOrdering::Acquire), 260);
            // Remaining 340 live nodes must drop cleanly when `w` goes out of scope.
        }
        assert_eq!(drops.load(AtomicOrdering::Acquire), 600);
    }

    #[test]
    fn reschedule_in_place_relinks_across_levels_with_zero_allocations() {
        let origin = Instant::now();
        let mut w = HierarchicalWheel::new();
        let h1 = w.insert_with_now(origin, origin + Duration::from_millis(20), (1u32, 10u32));
        let h2 = w.insert_with_now(origin, origin + Duration::from_millis(50), (2u32, 20u32));
        let cap_before = w.slab_capacity();
        assert_eq!(w.next_due(), Some(origin + Duration::from_millis(20)));

        // Reschedule h1 out to 30s (crosses L0 -> L2) and bump epoch 10 -> 11.
        assert!(w.reschedule_in_place(
            h1,
            origin + Duration::from_secs(30),
            |p| p.1 = 11
        ));
        assert_eq!(w.len(), 2);
        assert_eq!(w.slab_capacity(), cap_before);
        // Earliest must immediately refresh to h2 (50ms).
        assert_eq!(w.next_due(), Some(origin + Duration::from_millis(50)));

        // Reschedule h1 back earlier than h2 (15ms).
        assert!(w.reschedule_in_place(
            h1,
            origin + Duration::from_millis(15),
            |p| p.1 = 12
        ));
        assert_eq!(w.next_due(), Some(origin + Duration::from_millis(15)));

        let mut out = Vec::new();
        assert_eq!(
            w.expire_due(origin + Duration::from_millis(20), 16, &mut out),
            1
        );
        assert_eq!(out, vec![(1, 12)]);
        // Rescheduling an already-fired handle must return false.
        assert!(!w.reschedule_in_place(h1, origin + Duration::from_secs(1), |_| {}));
        assert_eq!(w.remove_by_slot(h2.slot_index()), Some((2, 20)));
        assert!(w.is_empty());
    }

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
            assert_eq!(
                w.expire_due(origin + Duration::from_millis(ms), 16, &mut out),
                1
            );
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
        assert_eq!(
            w.expire_due(origin + Duration::from_secs(5 * 3600), 16, &mut out),
            0
        );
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
            new_handles.push(w.insert(
                origin + Duration::from_secs(60 + (i % 60)),
                500_000 + i,
            ));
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

    fn assert_slab_invariants<T>(w: &HierarchicalWheel<T>) {
        let mut alloc_cnt = 0usize;
        let mut empty_cnt = 0usize;
        let mut live_sum = 0usize;
        let mut expected_partial = 0usize;
        let mut expected_empty = 0usize;
        for (ci, c) in w.nodes.chunks.iter().enumerate() {
            if c.nodes.is_empty() {
                assert_eq!(c.live, 0, "deallocated chunk {ci} has live={}", c.live);
                assert_eq!(c.free_head, NONE_LOCAL);
                assert_eq!(c.list_kind, CHUNK_LIST_NONE);
                assert_ne!(w.nodes.append_chunk, Some(ci));
            } else {
                alloc_cnt += 1;
                live_sum += c.live as usize;
                // Walk local free list and verify count + !is_occupied().
                let mut free_seen = 0usize;
                let mut cur = c.free_head;
                while cur != NONE_LOCAL {
                    let n = &c.nodes[cur as usize];
                    assert!(!n.is_occupied(), "free slot marked occupied in chunk {ci}");
                    free_seen += 1;
                    assert!(
                        free_seen <= c.nodes.len(),
                        "cycle in local free list of chunk {ci}"
                    );
                    cur = n.next as u16;
                }
                assert_eq!(
                    free_seen + c.live as usize,
                    c.nodes.len(),
                    "chunk {ci}: free({free_seen}) + live({}) != nodes.len({})",
                    c.live,
                    c.nodes.len()
                );
                if c.live == 0 {
                    empty_cnt += 1;
                    assert_eq!(c.list_kind, CHUNK_LIST_EMPTY);
                    expected_empty += 1;
                } else if c.free_head != NONE_LOCAL {
                    assert_eq!(c.list_kind, CHUNK_LIST_PARTIAL);
                    expected_partial += 1;
                } else {
                    assert_eq!(c.list_kind, CHUNK_LIST_NONE);
                }
            }
        }
        assert_eq!(alloc_cnt, w.nodes.allocated_chunks);
        assert_eq!(empty_cnt, w.nodes.empty_allocated_chunks);
        assert_eq!(live_sum, w.len);

        // Verify partial_head doubly-linked list integrity.
        let mut seen_p = 0usize;
        let mut prev = NONE;
        let mut cur = w.nodes.partial_head;
        while cur != NONE {
            let c = &w.nodes.chunks[cur as usize];
            assert_eq!(c.list_kind, CHUNK_LIST_PARTIAL);
            assert_eq!(c.prev_link, prev);
            prev = cur;
            cur = c.next_link;
            seen_p += 1;
            assert!(seen_p <= expected_partial, "cycle in partial_head list");
        }
        assert_eq!(seen_p, expected_partial);

        // Verify empty_head doubly-linked list integrity.
        let mut seen_e = 0usize;
        let mut prev = NONE;
        let mut cur = w.nodes.empty_head;
        while cur != NONE {
            let c = &w.nodes.chunks[cur as usize];
            assert_eq!(c.list_kind, CHUNK_LIST_EMPTY);
            assert_eq!(c.prev_link, prev);
            prev = cur;
            cur = c.next_link;
            seen_e += 1;
            assert!(seen_e <= expected_empty, "cycle in empty_head list");
        }
        assert_eq!(seen_e, expected_empty);
    }

    #[test]
    fn wheel_reclaim_threshold_boundaries_and_remove_path() {
        let mut w = HierarchicalWheel::new();
        let origin = Instant::now();
        // Pin 1 long timer in chunk 0 so wheel is never empty.
        let h_pin = w.insert(origin + Duration::from_secs(72 * 3600), 1u64);
        // Fill 16 chunks total (4096 slots = exact capacity threshold):
        // chunk 0 has h_pin + 255 shorts; chunks 1..16 have 15*256 = 3840 shorts.
        let mut chunks_handles: Vec<Vec<TimerHandle>> = Vec::new();
        let mut c0 = Vec::new();
        for i in 0..255u64 {
            c0.push(w.insert(origin + Duration::from_secs(10), 100 + i));
        }
        chunks_handles.push(c0);
        for c in 1..16usize {
            let mut ch = Vec::with_capacity(256);
            for i in 0..256u64 {
                ch.push(w.insert(origin + Duration::from_secs(10), (c as u64) * 1000 + i));
            }
            chunks_handles.push(ch);
        }
        assert_eq!(w.slab_capacity(), 4096);
        assert_slab_invariants(&w);

        // Empty 7 full chunks (chunks 1..8) via remove() -> empty_allocated_chunks == 7 (< 8),
        // so reclamation must NOT trigger yet.
        for handles in &chunks_handles[1..8] {
            for &h in handles {
                assert!(w.remove(h).is_some());
            }
        }
        assert_eq!(w.nodes.empty_allocated_chunks, 7);
        assert_eq!(w.slab_capacity(), 4096);
        assert_slab_invariants(&w);

        // Keep chunks 8..12 live enough that len*4 > 4096 (len = 2305 > 1024),
        // then empty chunk 8 -> empty_allocated_chunks == 8, BUT len*4 > capacity -> still NO reclaim!
        for &h in &chunks_handles[8] {
            assert!(w.remove(h).is_some());
        }
        assert_eq!(w.nodes.empty_allocated_chunks, 8);
        assert!(w.len() * 4 > w.slab_capacity());
        assert_eq!(w.slab_capacity(), 4096);

        // Now remove chunks 9..13 via remove() so len <= 1024 (len*4 <= 4096) -> remove() MUST trigger reclaim!
        for handles in &chunks_handles[9..13] {
            for &h in handles {
                assert!(w.remove(h).is_some());
            }
        }
        assert_slab_invariants(&w);
        assert!(
            w.slab_capacity() <= 1024,
            "remove() path failed to reclaim sparse chunks at boundary: cap={}",
            w.slab_capacity()
        );
        assert_eq!(w.remove(h_pin), Some(1));
        assert_slab_invariants(&w);
    }

    #[test]
    fn wheel_fragmented_reclaim_is_bounded_and_preserves_live_chunks() {
        let mut w = HierarchicalWheel::new();
        let origin = Instant::now();
        // Create 200 chunks, each holding 1 live 72h timer + 255 short timers.
        let mut live_pins = Vec::with_capacity(200);
        let mut shorts = Vec::with_capacity(200 * 255);
        for c in 0..200u64 {
            live_pins.push((c, w.insert(origin + Duration::from_secs(72 * 3600), c)));
            for i in 0..255u64 {
                shorts.push(w.insert(
                    origin + Duration::from_millis(50),
                    10_000 + c * 256 + i,
                ));
            }
        }
        // Plus 16 extra pure-short burst chunks at the tail.
        let mut burst = Vec::with_capacity(16 * 256);
        for i in 0..(16 * 256) as u64 {
            burst.push(w.insert(origin + Duration::from_millis(20), 900_000 + i));
        }
        assert_eq!(w.slab_capacity(), 216 * 256);
        // Drain all shorts -> 200 fragmented chunks (live=1 each) remain, 16 empty tail chunks reclaimed.
        let mut out = Vec::new();
        while let Some(due) = w.next_due() {
            if due > origin + Duration::from_secs(1) {
                break;
            }
            out.clear();
            w.expire_due(origin + Duration::from_secs(1), 4096, &mut out);
        }
        assert_eq!(w.len(), 200);
        assert_eq!(w.slab_capacity(), 200 * 256);
        assert_slab_invariants(&w);
        // Verify all 200 pinned 72h timers are intact.
        for (expected, h) in live_pins {
            assert_eq!(w.remove(h), Some(expected));
        }
        assert!(w.is_empty());
        assert!(w.slab_capacity() < 4096);
        assert_slab_invariants(&w);
    }

    #[test]
    fn wheel_randomized_differential_model_with_sparse_reclaim_and_invariants() {
        use std::collections::HashMap;
        let mut w = HierarchicalWheel::new();
        let origin = Instant::now();
        let mut now_ms = 0u64;
        let mut model: HashMap<TimerHandle, (Instant, u64)> = HashMap::new();
        let mut live_handles: Vec<TimerHandle> = Vec::new();
        let mut stale_handles: Vec<TimerHandle> = Vec::new();
        let mut seed = 0x9E37_79B9_7F4A_7C15u64;
        let mut next_rand = || -> u64 {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };

        // Pin 3 long-horizon timers so the wheel stays non-empty across burst/drain waves.
        for i in 0..3u64 {
            let at = origin + Duration::from_secs(72 * 3600 + i);
            let h = w.insert(at, u64::MAX - i);
            model.insert(h, (at, u64::MAX - i));
        }

        let mut next_payload = 1u64;
        for step in 0..25_000usize {
            let r = next_rand() % 100;
            if r < 40 || (step % 4000 < 1200 && r < 80) {
                // Burst inserts across short + medium + long horizons.
                let delay_ms = match next_rand() % 20 {
                    0 => 24 * 3600 * 1000 + (next_rand() % 10_000),
                    1 => 6 * 3600 * 1000 + (next_rand() % 10_000),
                    _ => next_rand() % 2_000,
                };
                let at = origin + Duration::from_millis(now_ms + delay_ms);
                let val = next_payload;
                next_payload += 1;
                let h = w.insert(at, val);
                assert!(
                    model.insert(h, (at, val)).is_none(),
                    "duplicate live TimerHandle"
                );
                live_handles.push(h);
            } else if r < 52 && !live_handles.is_empty() {
                // In-place reschedule to a new deadline!
                let idx = (next_rand() as usize) % live_handles.len();
                let h = live_handles[idx];
                let delay_ms = next_rand() % 5_000;
                let new_at = origin + Duration::from_millis(now_ms + delay_ms);
                let new_val = next_payload;
                next_payload += 1;
                assert!(w.reschedule_in_place(h, new_at, |v| *v = new_val));
                model.insert(h, (new_at, new_val));
            } else if r < 75 && !live_handles.is_empty() {
                // Random cancel.
                let idx = (next_rand() as usize) % live_handles.len();
                let h = live_handles.swap_remove(idx);
                let expected = model.remove(&h).map(|(_, v)| v);
                assert_eq!(w.remove(h), expected);
                if stale_handles.len() < 2048 {
                    stale_handles.push(h);
                }
            } else if r < 85 && !stale_handles.is_empty() {
                // Stale handle cancel & reschedule must ALWAYS return None / false.
                let idx = (next_rand() as usize) % stale_handles.len();
                let h = stale_handles[idx];
                assert_eq!(w.remove(h), None, "stale handle matched a live slot!");
                assert!(
                    !w.reschedule_in_place(h, origin + Duration::from_secs(1), |_| {}),
                    "stale handle rescheduled a live slot!"
                );
            } else {
                // Advance time and expire a batch.
                now_ms += 1 + (next_rand() % 400);
                let deadline = origin + Duration::from_millis(now_ms);
                let mut out = Vec::new();
                let fired = w.expire_due(deadline, 512, &mut out);
                assert_eq!(fired, out.len());
                // Remove fired payloads from model and verify each was actually due.
                let mut by_val: HashMap<u64, TimerHandle> = HashMap::new();
                for (&h, &(at, v)) in &model {
                    if at <= deadline {
                        by_val.insert(v, h);
                    }
                }
                let mut fired_now = std::collections::HashSet::with_capacity(out.len());
                for v in out {
                    let h = by_val
                        .remove(&v)
                        .expect("wheel fired unexpected or early timer");
                    let (at, _) = model.remove(&h).unwrap();
                    assert!(at <= deadline);
                    fired_now.insert(h);
                    if stale_handles.len() < 2048 {
                        stale_handles.push(h);
                    }
                }
                if !fired_now.is_empty() {
                    live_handles.retain(|h| !fired_now.contains(h));
                }
            }
            assert_eq!(w.len(), model.len());
            if step % 500 == 0 {
                assert_slab_invariants(&w);
                let expected_min = model.values().map(|&(at, _)| at).min();
                assert_eq!(w.next_due(), expected_min);
            }
        }
        assert_slab_invariants(&w);
        // Drain all remaining timers and confirm exact match with model.
        let mut out = Vec::new();
        let far = origin + Duration::from_secs(100 * 3600);
        while !w.is_empty() {
            w.expire_due(far, 1024, &mut out);
        }
        let mut expected_vals: Vec<u64> = model.values().map(|&(_, v)| v).collect();
        out.sort_unstable();
        expected_vals.sort_unstable();
        assert_eq!(
            out, expected_vals,
            "drained timer payloads diverged from reference model"
        );
        assert!(w.slab_capacity() < 4096);
        assert_slab_invariants(&w);
    }
}
