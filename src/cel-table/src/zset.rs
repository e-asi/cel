//! Redis-style sorted set table (`ZSetTable`) with O(1) `zscore` and
//! **O(log N)** `zadd`/`zincrby`/`zrem`/`zrank`/`zrevrank`/`zrange`/`zrevrange`/`zrange_by_score`
//! backed by a contiguous slab-allocated parent-linked Order-Statistic Treap +
//! single-hash `hashbrown::HashTable<u32>` member index (zero duplicate key storage).
//!
//! Kept strictly separate from the four lean Erlang ETS tables so ETS hot paths
//! pay zero extra metadata or indirection cost.

use crate::fast_hash::FastBuildHasher;
use crate::small_bytes::SmallBytes;
use crate::snapshots::Error;
use hashbrown::hash_table::Entry as HashTableEntry;
use hashbrown::HashTable;
use std::cmp::Ordering;
use std::collections::hash_map::RandomState;
use std::hash::BuildHasher;
use std::mem::MaybeUninit;
use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};

const NONE: u32 = 0;
const MAX_POOL_ENTRIES: usize = 4;
const INLINE_STACK_CAP: usize = 64;

#[repr(align(64))]
struct CachePadded<T>(T);

#[derive(Clone, Copy, Debug)]
struct OrderedScore(f64);

impl OrderedScore {
    #[inline]
    fn new(v: f64) -> Result<Self, String> {
        if v.is_nan() {
            return Err("zset score cannot be NaN".into());
        }
        let norm = if v == 0.0 { 0.0 } else { v };
        Ok(Self(norm))
    }
}

impl PartialEq for OrderedScore {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.0.to_bits() == other.0.to_bits()
    }
}
impl Eq for OrderedScore {}

impl PartialOrd for OrderedScore {
    #[inline]
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for OrderedScore {
    #[inline(always)]
    fn cmp(&self, other: &Self) -> Ordering {
        if self.0 < other.0 {
            Ordering::Less
        } else if self.0 > other.0 {
            Ordering::Greater
        } else {
            Ordering::Equal
        }
    }
}

/// Inline-first traversal stack avoiding heap allocation and zero-init memset
/// for all normal treap depths (<= 64) while spilling cleanly for deep trees.
struct RangeStack {
    inline: [MaybeUninit<(u32, usize, bool)>; INLINE_STACK_CAP],
    inline_len: usize,
    overflow: Vec<(u32, usize, bool)>,
}

impl RangeStack {
    #[inline]
    fn new() -> Self {
        Self {
            inline: [const { MaybeUninit::uninit() }; INLINE_STACK_CAP],
            inline_len: 0,
            overflow: Vec::new(),
        }
    }

    #[inline]
    fn push(&mut self, item: (u32, usize, bool)) {
        if self.inline_len < INLINE_STACK_CAP {
            self.inline[self.inline_len].write(item);
            self.inline_len += 1;
        } else {
            self.overflow.push(item);
        }
    }

    #[inline]
    fn pop(&mut self) -> Option<(u32, usize, bool)> {
        if let Some(item) = self.overflow.pop() {
            return Some(item);
        }
        if self.inline_len > 0 {
            self.inline_len -= 1;
            // SAFETY: slots `0..self.inline_len` were initialized via `write`.
            return Some(unsafe { self.inline[self.inline_len].assume_init() });
        }
        None
    }
}

/// Parent-linked Order-Statistic Treap node stored in a contiguous `Vec<TreapNode>`
/// slab (56 bytes exact, filling alignment padding with `parent: u32`).
struct TreapNode {
    priority: u64,
    score: OrderedScore,
    size: u32,
    left: u32,
    right: u32,
    parent: u32,
    member: SmallBytes,
}

const _: () = assert!(std::mem::size_of::<TreapNode>() == 56);

impl TreapNode {
    #[inline]
    fn sentinel() -> Self {
        Self {
            score: OrderedScore(0.0),
            member: SmallBytes::new(),
            priority: 0,
            size: 0,
            left: NONE,
            right: NONE,
            parent: NONE,
        }
    }

    #[inline]
    fn new(score: OrderedScore, member: SmallBytes, priority: u64) -> Self {
        Self {
            score,
            member,
            priority,
            size: 1,
            left: NONE,
            right: NONE,
            parent: NONE,
        }
    }

    #[inline(always)]
    fn subtree_size(nodes: &[Self], idx: u32) -> u32 {
        // nodes[0] is the permanent sentinel with size == 0, avoiding a branch.
        nodes[idx as usize].size
    }

    #[inline(always)]
    fn set_left(nodes: &mut [Self], parent: u32, child: u32) {
        nodes[parent as usize].left = child;
        if child != NONE {
            nodes[child as usize].parent = parent;
        }
    }

    #[inline(always)]
    fn set_right(nodes: &mut [Self], parent: u32, child: u32) {
        nodes[parent as usize].right = child;
        if child != NONE {
            nodes[child as usize].parent = parent;
        }
    }

    #[inline(always)]
    fn update(nodes: &mut [Self], idx: u32) {
        let (l, r) = {
            let n = &nodes[idx as usize];
            (n.left, n.right)
        };
        let sz = 1 + Self::subtree_size(nodes, l) + Self::subtree_size(nodes, r);
        nodes[idx as usize].size = sz;
    }

    #[inline(always)]
    fn cmp_key(&self, score: OrderedScore, member: &[u8]) -> Ordering {
        if self.score.0 < score.0 {
            Ordering::Less
        } else if self.score.0 > score.0 {
            Ordering::Greater
        } else {
            self.member.cmp_slice(member)
        }
    }

    fn split(nodes: &mut [Self], mut cur: u32, score: OrderedScore, member: &[u8]) -> (u32, u32) {
        let mut left_root = NONE;
        let mut left_tail = NONE;
        let mut right_root = NONE;
        let mut right_tail = NONE;
        while cur != NONE {
            if nodes[cur as usize].cmp_key(score, member) == Ordering::Less {
                let next = nodes[cur as usize].right;
                if left_tail == NONE {
                    left_root = cur;
                    nodes[cur as usize].parent = NONE;
                } else {
                    nodes[left_tail as usize].right = cur;
                    nodes[cur as usize].parent = left_tail;
                }
                left_tail = cur;
                cur = next;
            } else {
                let next = nodes[cur as usize].left;
                if right_tail == NONE {
                    right_root = cur;
                    nodes[cur as usize].parent = NONE;
                } else {
                    nodes[right_tail as usize].left = cur;
                    nodes[cur as usize].parent = right_tail;
                }
                right_tail = cur;
                cur = next;
            }
        }
        if left_tail != NONE {
            nodes[left_tail as usize].right = NONE;
            let mut p = left_tail;
            while p != NONE {
                Self::update(nodes, p);
                p = nodes[p as usize].parent;
            }
        }
        if right_tail != NONE {
            nodes[right_tail as usize].left = NONE;
            let mut p = right_tail;
            while p != NONE {
                Self::update(nodes, p);
                p = nodes[p as usize].parent;
            }
        }
        (left_root, right_root)
    }

    fn merge(nodes: &mut [Self], mut a: u32, mut b: u32) -> u32 {
        if a == NONE {
            if b != NONE {
                nodes[b as usize].parent = NONE;
            }
            return b;
        }
        if b == NONE {
            nodes[a as usize].parent = NONE;
            return a;
        }
        let mut root = NONE;
        let mut tail = NONE;
        let mut tail_went_right = false;
        while a != NONE && b != NONE {
            if nodes[a as usize].priority >= nodes[b as usize].priority {
                let next_a = nodes[a as usize].right;
                if tail == NONE {
                    root = a;
                    nodes[a as usize].parent = NONE;
                } else if tail_went_right {
                    nodes[tail as usize].right = a;
                    nodes[a as usize].parent = tail;
                } else {
                    nodes[tail as usize].left = a;
                    nodes[a as usize].parent = tail;
                }
                tail = a;
                tail_went_right = true;
                a = next_a;
            } else {
                let next_b = nodes[b as usize].left;
                if tail == NONE {
                    root = b;
                    nodes[b as usize].parent = NONE;
                } else if tail_went_right {
                    nodes[tail as usize].right = b;
                    nodes[b as usize].parent = tail;
                } else {
                    nodes[tail as usize].left = b;
                    nodes[b as usize].parent = tail;
                }
                tail = b;
                tail_went_right = false;
                b = next_b;
            }
        }
        let rem = if a != NONE { a } else { b };
        if tail_went_right {
            Self::set_right(nodes, tail, rem);
        } else {
            Self::set_left(nodes, tail, rem);
        }
        let mut p = tail;
        while p != NONE {
            Self::update(nodes, p);
            p = nodes[p as usize].parent;
        }
        root
    }

    fn insert(
        nodes: &mut [Self],
        root: u32,
        new_idx: u32,
        score: OrderedScore,
        member: &[u8],
        priority: u64,
    ) -> u32 {
        let mut cur = root;
        let mut parent = NONE;
        let mut went_right = false;
        while cur != NONE && priority < nodes[cur as usize].priority {
            nodes[cur as usize].size += 1;
            parent = cur;
            if nodes[cur as usize].cmp_key(score, member) == Ordering::Less {
                cur = nodes[cur as usize].right;
                went_right = true;
            } else {
                cur = nodes[cur as usize].left;
                went_right = false;
            }
        }
        let (l, r) = if cur != NONE {
            Self::split(nodes, cur, score, member)
        } else {
            (NONE, NONE)
        };
        Self::set_left(nodes, new_idx, l);
        Self::set_right(nodes, new_idx, r);
        Self::update(nodes, new_idx);
        if parent == NONE {
            nodes[new_idx as usize].parent = NONE;
            new_idx
        } else {
            if went_right {
                Self::set_right(nodes, parent, new_idx);
            } else {
                Self::set_left(nodes, parent, new_idx);
            }
            root
        }
    }

    /// Detach known node `idx` directly via `parent` links (zero key comparisons).
    fn take_idx(nodes: &mut [Self], mut root: u32, idx: u32) -> u32 {
        let p = nodes[idx as usize].parent;
        let l = nodes[idx as usize].left;
        let r = nodes[idx as usize].right;
        nodes[idx as usize].left = NONE;
        nodes[idx as usize].right = NONE;
        nodes[idx as usize].parent = NONE;
        nodes[idx as usize].size = 1;
        let merged = Self::merge(nodes, l, r);
        if p == NONE {
            root = merged;
            if merged != NONE {
                nodes[merged as usize].parent = NONE;
            }
            return root;
        }
        if nodes[p as usize].left == idx {
            Self::set_left(nodes, p, merged);
        } else {
            Self::set_right(nodes, p, merged);
        }
        let mut cur = p;
        while cur != NONE {
            nodes[cur as usize].size -= 1;
            cur = nodes[cur as usize].parent;
        }
        root
    }

    /// O(1) amortized in-place score update directly from known node `idx`:
    /// checks only the immediate BST successor (on increase) or predecessor (on decrease).
    #[inline]
    fn try_update_score_in_place_at(
        nodes: &mut [Self],
        idx: u32,
        member: &[u8],
        old: OrderedScore,
        new: OrderedScore,
    ) -> bool {
        match new.cmp(&old) {
            Ordering::Equal => return true,
            Ordering::Greater => {
                // Find immediate BST successor of `idx`.
                let succ = if nodes[idx as usize].right != NONE {
                    let mut s = nodes[idx as usize].right;
                    while nodes[s as usize].left != NONE {
                        s = nodes[s as usize].left;
                    }
                    s
                } else {
                    let mut cur = idx;
                    let mut p = nodes[cur as usize].parent;
                    while p != NONE && nodes[p as usize].right == cur {
                        cur = p;
                        p = nodes[cur as usize].parent;
                    }
                    p
                };
                if succ != NONE && nodes[succ as usize].cmp_key(new, member) != Ordering::Greater {
                    return false;
                }
            }
            Ordering::Less => {
                // Find immediate BST predecessor of `idx`.
                let pred = if nodes[idx as usize].left != NONE {
                    let mut s = nodes[idx as usize].left;
                    while nodes[s as usize].right != NONE {
                        s = nodes[s as usize].right;
                    }
                    s
                } else {
                    let mut cur = idx;
                    let mut p = nodes[cur as usize].parent;
                    while p != NONE && nodes[p as usize].left == cur {
                        cur = p;
                        p = nodes[cur as usize].parent;
                    }
                    p
                };
                if pred != NONE && nodes[pred as usize].cmp_key(new, member) != Ordering::Less {
                    return false;
                }
            }
        }
        nodes[idx as usize].score = new;
        true
    }

    /// Expected O(log N) ascending 0-based rank (top-down for L1 & branch-predictor locality).
    #[inline]
    fn rank(nodes: &[Self], root: u32, score: OrderedScore, member: &[u8]) -> Option<usize> {
        let mut cur = root;
        let mut acc = 0usize;
        while cur != NONE {
            let node = &nodes[cur as usize];
            match node.cmp_key(score, member) {
                Ordering::Equal => return Some(acc + Self::subtree_size(nodes, node.left) as usize),
                Ordering::Greater => cur = node.left,
                Ordering::Less => {
                    acc += Self::subtree_size(nodes, node.left) as usize + 1;
                    cur = node.right;
                }
            }
        }
        None
    }

    /// Expected O(log N + K) iterative ascending range `[start, stop]` (inclusive, 0-based).
    fn collect_range_asc(
        nodes: &[Self],
        root: u32,
        base_rank: usize,
        start: usize,
        stop: usize,
        limit: usize,
        out: &mut Vec<ZSetEntry>,
    ) {
        if root == NONE || limit == 0 || start > stop {
            return;
        }
        let mut stack = RangeStack::new();
        stack.push((root, base_rank, false));
        while let Some((idx, base, emit_only)) = stack.pop() {
            if out.len() >= limit {
                break;
            }
            let n = &nodes[idx as usize];
            if emit_only {
                out.push((n.member.to_arc(), n.score.0));
                continue;
            }
            let end_rank = base + n.size as usize - 1;
            if end_rank < start || base > stop {
                continue;
            }
            let left_size = Self::subtree_size(nodes, n.left) as usize;
            let my_rank = base + left_size;
            if stop > my_rank && n.right != NONE {
                stack.push((n.right, my_rank + 1, false));
            }
            if my_rank >= start && my_rank <= stop {
                stack.push((idx, my_rank, true));
            }
            if start < my_rank && n.left != NONE {
                stack.push((n.left, base, false));
            }
        }
    }

    /// Expected O(log N + K) iterative descending range `[start, stop]` (inclusive, 0-based).
    fn collect_range_desc(
        nodes: &[Self],
        root: u32,
        base_rank: usize,
        start: usize,
        stop: usize,
        limit: usize,
        out: &mut Vec<ZSetEntry>,
    ) {
        if root == NONE || limit == 0 || start > stop {
            return;
        }
        let mut stack = RangeStack::new();
        stack.push((root, base_rank, false));
        while let Some((idx, base, emit_only)) = stack.pop() {
            if out.len() >= limit {
                break;
            }
            let n = &nodes[idx as usize];
            if emit_only {
                out.push((n.member.to_arc(), n.score.0));
                continue;
            }
            let end_rank = base + n.size as usize - 1;
            if end_rank < start || base > stop {
                continue;
            }
            let right_size = Self::subtree_size(nodes, n.right) as usize;
            let my_rank = base + right_size;
            if stop > my_rank && n.left != NONE {
                stack.push((n.left, my_rank + 1, false));
            }
            if my_rank >= start && my_rank <= stop {
                stack.push((idx, my_rank, true));
            }
            if start < my_rank && n.right != NONE {
                stack.push((n.right, base, false));
            }
        }
    }

    /// Expected O(log N + K) score-bounded ascending range `[min_ord, max_ord]`.
    fn collect_by_score(
        nodes: &[Self],
        idx: u32,
        min_ord: OrderedScore,
        max_ord: OrderedScore,
        limit: usize,
        out: &mut Vec<ZSetEntry>,
    ) {
        if idx == NONE || out.len() >= limit {
            return;
        }
        let n = &nodes[idx as usize];
        if n.score >= min_ord {
            Self::collect_by_score(nodes, n.left, min_ord, max_ord, limit, out);
        }
        if out.len() < limit && n.score >= min_ord && n.score <= max_ord {
            out.push((n.member.to_arc(), n.score.0));
        }
        if out.len() < limit && n.score <= max_ord {
            Self::collect_by_score(nodes, n.right, min_ord, max_ord, limit, out);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn visit_range<E>(
        nodes: &[Self],
        root: u32,
        base_rank: usize,
        start: usize,
        stop: usize,
        limit: usize,
        reverse: bool,
        f: &mut impl FnMut(&SmallBytes, f64) -> Result<(), E>,
    ) -> Result<usize, E> {
        if root == NONE || limit == 0 || start > stop {
            return Ok(0);
        }
        let mut count = 0usize;
        let mut stack = RangeStack::new();
        stack.push((root, base_rank, false));
        while let Some((idx, base, emit_only)) = stack.pop() {
            if count >= limit {
                break;
            }
            let n = &nodes[idx as usize];
            if emit_only {
                f(&n.member, n.score.0)?;
                count += 1;
                continue;
            }
            let end_rank = base + n.size as usize - 1;
            if end_rank < start || base > stop {
                continue;
            }
            if reverse {
                let right_size = Self::subtree_size(nodes, n.right) as usize;
                let my_rank = base + right_size;
                if stop > my_rank && n.left != NONE {
                    stack.push((n.left, my_rank + 1, false));
                }
                if my_rank >= start && my_rank <= stop {
                    stack.push((idx, my_rank, true));
                }
                if start < my_rank && n.right != NONE {
                    stack.push((n.right, base, false));
                }
            } else {
                let left_size = Self::subtree_size(nodes, n.left) as usize;
                let my_rank = base + left_size;
                if stop > my_rank && n.right != NONE {
                    stack.push((n.right, my_rank + 1, false));
                }
                if my_rank >= start && my_rank <= stop {
                    stack.push((idx, my_rank, true));
                }
                if start < my_rank && n.left != NONE {
                    stack.push((n.left, base, false));
                }
            }
        }
        Ok(count)
    }

    fn visit_by_score<E>(
        nodes: &[Self],
        idx: u32,
        min_ord: OrderedScore,
        max_ord: OrderedScore,
        limit: usize,
        count: &mut usize,
        f: &mut impl FnMut(&SmallBytes, f64) -> Result<(), E>,
    ) -> Result<(), E> {
        if idx == NONE || *count >= limit {
            return Ok(());
        }
        let n = &nodes[idx as usize];
        if n.score >= min_ord {
            Self::visit_by_score(nodes, n.left, min_ord, max_ord, limit, count, f)?;
        }
        if *count < limit && n.score >= min_ord && n.score <= max_ord {
            f(&n.member, n.score.0)?;
            *count += 1;
        }
        if *count < limit && n.score <= max_ord {
            Self::visit_by_score(nodes, n.right, min_ord, max_ord, limit, count, f)?;
        }
        Ok(())
    }
}

struct ZSetInner {
    hasher: FastBuildHasher,
    scores: HashTable<u32>,
    nodes: Vec<TreapNode>,
    free_list: Vec<u32>,
    root: u32,
    payload_bytes: usize,
    rng_state: u64,
}

impl ZSetInner {
    fn new() -> Self {
        Self {
            hasher: FastBuildHasher::new(),
            scores: HashTable::new(),
            nodes: vec![TreapNode::sentinel()],
            free_list: Vec::new(),
            root: NONE,
            payload_bytes: 0,
            rng_state: RandomState::new().hash_one(0x9e37_79b9_7f4a_7c15u64) | 1,
        }
    }

    #[inline]
    fn free_node(&mut self, idx: u32) -> SmallBytes {
        let node = &mut self.nodes[idx as usize];
        let member = std::mem::take(&mut node.member);
        node.left = NONE;
        node.right = NONE;
        node.parent = NONE;
        node.size = 0;
        self.free_list.push(idx);
        member
    }

    #[inline]
    fn move_score(&mut self, idx: u32, member: &[u8], old: OrderedScore, new: OrderedScore) {
        if old == new {
            return;
        }
        if TreapNode::try_update_score_in_place_at(&mut self.nodes, idx, member, old, new) {
            return;
        }
        let new_root = TreapNode::take_idx(&mut self.nodes, self.root, idx);
        self.nodes[idx as usize].score = new;
        let prio = self.nodes[idx as usize].priority;
        let root = TreapNode::insert(&mut self.nodes, new_root, idx, new, member, prio);
        if root != NONE {
            self.nodes[root as usize].parent = NONE;
        }
        self.root = root;
    }
}

fn zset_inner_pool() -> &'static Mutex<Vec<ZSetInner>> {
    static POOL: OnceLock<Mutex<Vec<ZSetInner>>> = OnceLock::new();
    POOL.get_or_init(|| Mutex::new(Vec::new()))
}

pub type ZSetEntry = (Arc<[u8]>, f64);

const ZSET_SCORE_SHARDS: usize = 64;

pub struct ZSetTable {
    inner: RwLock<ZSetInner>,
    score_hasher: FastBuildHasher,
    score_shards: Box<[CachePadded<RwLock<HashTable<(SmallBytes, f64)>>>]>,
    max_entries: usize,
    max_bytes: usize,
    used_bytes: CachePadded<AtomicUsize>,
    entry_count: CachePadded<AtomicUsize>,
}

impl Drop for ZSetTable {
    fn drop(&mut self) {
        let Ok(guard) = self.inner.get_mut() else {
            return;
        };
        guard.scores.clear();
        guard.nodes.truncate(1);
        if guard.nodes.is_empty() {
            guard.nodes.push(TreapNode::sentinel());
        }
        guard.free_list.clear();
        guard.root = NONE;
        guard.payload_bytes = 0;
        if guard.scores.capacity() >= 8192 {
            guard.scores.shrink_to_fit(|_| 0);
        }
        if guard.nodes.capacity() >= 8192 {
            guard.nodes.shrink_to_fit();
            guard.free_list.shrink_to_fit();
        }
        let mut pool = zset_inner_pool().lock().unwrap_or_else(|e| e.into_inner());
        if pool.len() < MAX_POOL_ENTRIES {
            let empty = ZSetInner {
                hasher: guard.hasher,
                scores: HashTable::new(),
                nodes: Vec::new(),
                free_list: Vec::new(),
                root: NONE,
                payload_bytes: 0,
                rng_state: 1,
            };
            pool.push(std::mem::replace(guard, empty));
        }
    }
}

impl ZSetTable {
    pub fn new(max_entries: usize, max_bytes: usize) -> Self {
        let mut inner = {
            let mut pool = zset_inner_pool().lock().unwrap_or_else(|e| e.into_inner());
            pool.pop().unwrap_or_else(ZSetInner::new)
        };
        let score_hasher = inner.hasher;
        inner.hasher = score_hasher;
        let score_shards = (0..ZSET_SCORE_SHARDS)
            .map(|_| CachePadded(RwLock::new(HashTable::new())))
            .collect::<Vec<_>>()
            .into_boxed_slice();
        Self {
            inner: RwLock::new(inner),
            score_hasher,
            score_shards,
            max_entries: max_entries.max(1),
            max_bytes: max_bytes.max(1),
            used_bytes: CachePadded(AtomicUsize::new(0)),
            entry_count: CachePadded(AtomicUsize::new(0)),
        }
    }

    #[inline(always)]
    fn score_shard_idx(hash: u64) -> usize {
        ((hash >> 32) as usize) & (ZSET_SCORE_SHARDS - 1)
    }

    #[inline]
    fn upsert_score_shard(&self, hash: u64, member: &[u8], score: f64) {
        let hasher = self.score_hasher;
        let mut shard = self.score_shards[Self::score_shard_idx(hash)]
            .0
            .write()
            .unwrap_or_else(|e| e.into_inner());
        match shard.entry(
            hash,
            |(k, _)| k.eq_slice(member),
            |(k, _)| hasher.hash_bytes(k.as_slice()),
        ) {
            HashTableEntry::Occupied(mut occ) => {
                occ.get_mut().1 = score;
            }
            HashTableEntry::Vacant(vac) => {
                vac.insert((SmallBytes::from_slice(member), score));
            }
        }
    }

    #[inline]
    fn remove_score_shard(&self, hash: u64, member: &[u8]) {
        let mut shard = self.score_shards[Self::score_shard_idx(hash)]
            .0
            .write()
            .unwrap_or_else(|e| e.into_inner());
        if let Ok(occ) = shard.find_entry(hash, |(k, _)| k.eq_slice(member)) {
            occ.remove();
        }
    }

    pub fn len(&self) -> usize {
        self.entry_count.0.load(AtomicOrdering::Acquire)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn limits(&self) -> (usize, usize) {
        (self.max_entries, self.max_bytes)
    }

    pub fn reclamation_size(&mut self) -> (usize, usize) {
        (
            self.inner
                .get_mut()
                .unwrap_or_else(|e| e.into_inner())
                .scores
                .capacity(),
            self.used_bytes(),
        )
    }

    pub fn used_bytes(&self) -> usize {
        self.used_bytes.0.load(AtomicOrdering::Acquire)
    }

    pub fn zadd(&self, member: &[u8], score: f64) -> Result<bool, String> {
        let ord = OrderedScore::new(score)?;
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        let hasher = guard.hasher;
        let hash = hasher.hash_bytes(member);
        let max_entries = self.max_entries;
        let max_bytes = self.max_bytes;
        let ZSetInner {
            scores,
            nodes,
            free_list,
            root,
            payload_bytes,
            rng_state,
            ..
        } = &mut *guard;
        let cur_len = scores.len();
        match scores.entry(
            hash,
            |&i| nodes[i as usize].member.eq_slice(member),
            |&i| hasher.hash_bytes(nodes[i as usize].member.as_slice()),
        ) {
            HashTableEntry::Occupied(occ) => {
                let idx = *occ.get();
                let old = nodes[idx as usize].score;
                guard.move_score(idx, member, old, ord);
                self.upsert_score_shard(hash, member, ord.0);
                Ok(false)
            }
            HashTableEntry::Vacant(vac) => {
                if cur_len >= max_entries {
                    return Err(error_msg(Error::Full));
                }
                let delta = member.len().saturating_add(8);
                let new_bytes = payload_bytes.saturating_add(delta);
                if new_bytes > max_bytes {
                    return Err(error_msg(Error::ByteLimit));
                }
                let mut x = *rng_state;
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                *rng_state = x;
                let prio = x;
                let new_idx = if let Some(idx) = free_list.pop() {
                    nodes[idx as usize] = TreapNode::new(ord, SmallBytes::from_slice(member), prio);
                    idx
                } else {
                    let idx = u32::try_from(nodes.len())
                        .ok()
                        .filter(|&i| i != NONE)
                        .ok_or_else(|| error_msg(Error::Full))?;
                    nodes.push(TreapNode::new(ord, SmallBytes::from_slice(member), prio));
                    idx
                };
                let new_root = TreapNode::insert(nodes, *root, new_idx, ord, member, prio);
                if new_root != NONE {
                    nodes[new_root as usize].parent = NONE;
                }
                *root = new_root;
                vac.insert(new_idx);
                *payload_bytes = new_bytes;
                let new_len = cur_len + 1;
                self.upsert_score_shard(hash, member, ord.0);
                self.used_bytes.0.store(new_bytes, AtomicOrdering::Release);
                self.entry_count.0.store(new_len, AtomicOrdering::Release);
                Ok(true)
            }
        }
    }

    pub fn zincrby(&self, member: &[u8], delta: f64) -> Result<f64, String> {
        if delta.is_nan() {
            return Err("zset delta cannot be NaN".into());
        }
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        let hasher = guard.hasher;
        let hash = hasher.hash_bytes(member);
        let max_entries = self.max_entries;
        let max_bytes = self.max_bytes;
        let ZSetInner {
            scores,
            nodes,
            free_list,
            root,
            payload_bytes,
            rng_state,
            ..
        } = &mut *guard;
        let cur_len = scores.len();
        match scores.entry(
            hash,
            |&i| nodes[i as usize].member.eq_slice(member),
            |&i| hasher.hash_bytes(nodes[i as usize].member.as_slice()),
        ) {
            HashTableEntry::Occupied(occ) => {
                let idx = *occ.get();
                let old = nodes[idx as usize].score;
                let updated = OrderedScore::new(old.0 + delta)?;
                guard.move_score(idx, member, old, updated);
                self.upsert_score_shard(hash, member, updated.0);
                Ok(updated.0)
            }
            HashTableEntry::Vacant(vac) => {
                let new_ord = OrderedScore::new(delta)?;
                if cur_len >= max_entries {
                    return Err(error_msg(Error::Full));
                }
                let bytes_delta = member.len().saturating_add(8);
                let new_bytes = payload_bytes.saturating_add(bytes_delta);
                if new_bytes > max_bytes {
                    return Err(error_msg(Error::ByteLimit));
                }
                let mut x = *rng_state;
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                *rng_state = x;
                let prio = x;
                let new_idx = if let Some(idx) = free_list.pop() {
                    nodes[idx as usize] =
                        TreapNode::new(new_ord, SmallBytes::from_slice(member), prio);
                    idx
                } else {
                    let idx = u32::try_from(nodes.len())
                        .ok()
                        .filter(|&i| i != NONE)
                        .ok_or_else(|| error_msg(Error::Full))?;
                    nodes.push(TreapNode::new(new_ord, SmallBytes::from_slice(member), prio));
                    idx
                };
                let new_root = TreapNode::insert(nodes, *root, new_idx, new_ord, member, prio);
                if new_root != NONE {
                    nodes[new_root as usize].parent = NONE;
                }
                *root = new_root;
                vac.insert(new_idx);
                *payload_bytes = new_bytes;
                let new_len = cur_len + 1;
                self.upsert_score_shard(hash, member, new_ord.0);
                self.used_bytes.0.store(new_bytes, AtomicOrdering::Release);
                self.entry_count.0.store(new_len, AtomicOrdering::Release);
                Ok(new_ord.0)
            }
        }
    }

    /// Sharded O(1) point score lookup (#33): reads only one of 64 `CachePadded` score shards
    /// without contending on the global Treap `inner` `RwLock`.
    pub fn zscore(&self, member: &[u8]) -> Option<f64> {
        let hash = self.score_hasher.hash_bytes(member);
        let shard = self.score_shards[Self::score_shard_idx(hash)]
            .0
            .read()
            .unwrap_or_else(|e| e.into_inner());
        shard
            .find(hash, |(k, _)| k.eq_slice(member))
            .map(|&(_, s)| s)
    }

    pub fn zrem(&self, member: &[u8]) -> bool {
        let removed_member = {
            let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
            let hasher = guard.hasher;
            let hash = hasher.hash_bytes(member);
            let idx = {
                let ZSetInner { scores, nodes, .. } = &mut *guard;
                let Ok(occ) =
                    scores.find_entry(hash, |&i| nodes[i as usize].member.eq_slice(member))
                else {
                    return false;
                };
                occ.remove().0
            };
            let root = guard.root;
            guard.root = TreapNode::take_idx(&mut guard.nodes, root, idx);
            let freed_member = guard.free_node(idx);
            let cap = guard.scores.capacity();
            if cap >= 8192 && guard.scores.len() <= cap / 4 {
                let ZSetInner { scores, nodes, .. } = &mut *guard;
                scores.shrink_to_fit(|&i| hasher.hash_bytes(nodes[i as usize].member.as_slice()));
            }
            self.remove_score_shard(hash, member);
            let bytes_delta = freed_member.len().saturating_add(8);
            guard.payload_bytes -= bytes_delta;
            self.used_bytes
                .0
                .store(guard.payload_bytes, AtomicOrdering::Release);
            self.entry_count
                .0
                .store(guard.scores.len(), AtomicOrdering::Release);
            freed_member
        };
        drop(removed_member);
        true
    }

    /// Expected O(log N) 0-based ascending rank.
    pub fn zrank(&self, member: &[u8]) -> Option<usize> {
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        let hash = guard.hasher.hash_bytes(member);
        let &idx = guard
            .scores
            .find(hash, |&i| guard.nodes[i as usize].member.eq_slice(member))?;
        let ord = guard.nodes[idx as usize].score;
        TreapNode::rank(&guard.nodes, guard.root, ord, member)
    }

    /// Expected O(log N) 0-based descending rank.
    pub fn zrevrank(&self, member: &[u8]) -> Option<usize> {
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        let hash = guard.hasher.hash_bytes(member);
        let &idx = guard
            .scores
            .find(hash, |&i| guard.nodes[i as usize].member.eq_slice(member))?;
        let ord = guard.nodes[idx as usize].score;
        let asc = TreapNode::rank(&guard.nodes, guard.root, ord, member)?;
        let total = TreapNode::subtree_size(&guard.nodes, guard.root) as usize;
        total.checked_sub(1)?.checked_sub(asc)
    }

    /// Page by rank without copying complete member binaries or waiting for a writer.
    pub fn preview(
        &self,
        cursor: u64,
        limit: usize,
    ) -> Option<(Option<u64>, Vec<crate::snapshots::RowPreview>)> {
        let start = usize::try_from(cursor).ok()?;
        let limit = limit.clamp(1, 64);
        let guard = self.inner.try_read().ok()?;
        let mut members = Vec::with_capacity(limit);
        TreapNode::collect_range_asc(
            &guard.nodes,
            guard.root,
            0,
            start,
            start.saturating_add(limit - 1),
            limit,
            &mut members,
        );
        let end = start.saturating_add(members.len());
        let next = (end < guard.scores.len()).then_some(end as u64);
        drop(guard);
        let rows = members
            .into_iter()
            .map(|(member, score)| {
                crate::snapshots::RowPreview::from_slices(&member, score.to_string().as_bytes())
            })
            .collect();
        Some((next, rows))
    }

    /// Expected O(log N + K) inclusive 0-based ascending range `[start, stop]`.
    pub fn zrange(&self, start: usize, stop: usize, max_items: usize) -> Vec<ZSetEntry> {
        if start > stop || max_items == 0 {
            return Vec::new();
        }
        let limit = (stop - start).saturating_add(1).min(max_items);
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        let mut out = Vec::with_capacity(limit.min(256));
        TreapNode::collect_range_asc(&guard.nodes, guard.root, 0, start, stop, limit, &mut out);
        out
    }

    /// Expected O(log N + K) inclusive 0-based descending range `[start, stop]`.
    pub fn zrevrange(&self, start: usize, stop: usize, max_items: usize) -> Vec<ZSetEntry> {
        if start > stop || max_items == 0 {
            return Vec::new();
        }
        let limit = (stop - start).saturating_add(1).min(max_items);
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        let mut out = Vec::with_capacity(limit.min(256));
        TreapNode::collect_range_desc(&guard.nodes, guard.root, 0, start, stop, limit, &mut out);
        out
    }

    /// Expected O(log N + K) score-bounded ascending scan `[min_score, max_score]`.
    pub fn zrange_by_score(
        &self,
        min_score: f64,
        max_score: f64,
        limit: usize,
    ) -> Result<Vec<ZSetEntry>, String> {
        let min_ord = OrderedScore::new(min_score)?;
        let max_ord = OrderedScore::new(max_score)?;
        if min_ord > max_ord || limit == 0 {
            return Ok(Vec::new());
        }
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        let mut out = Vec::with_capacity(limit.min(256));
        TreapNode::collect_by_score(&guard.nodes, guard.root, min_ord, max_ord, limit, &mut out);
        Ok(out)
    }

    pub fn zrange_for_each<E>(
        &self,
        start: usize,
        stop: usize,
        max_items: usize,
        reverse: bool,
        mut f: impl FnMut(&SmallBytes, f64) -> Result<(), E>,
    ) -> Result<usize, E> {
        if start > stop || max_items == 0 {
            return Ok(0);
        }
        let limit = (stop - start).saturating_add(1).min(max_items);
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        TreapNode::visit_range(&guard.nodes, guard.root, 0, start, stop, limit, reverse, &mut f)
    }

    pub fn zrange_by_score_for_each<E>(
        &self,
        min_score: f64,
        max_score: f64,
        limit: usize,
        mut f: impl FnMut(&SmallBytes, f64) -> Result<(), E>,
    ) -> Result<usize, Result<String, E>> {
        let min_ord = OrderedScore::new(min_score).map_err(Ok)?;
        let max_ord = OrderedScore::new(max_score).map_err(Ok)?;
        if min_ord > max_ord || limit == 0 {
            return Ok(0);
        }
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        let mut count = 0usize;
        TreapNode::visit_by_score(
            &guard.nodes,
            guard.root,
            min_ord,
            max_ord,
            limit,
            &mut count,
            &mut f,
        )
        .map_err(Err)?;
        Ok(count)
    }

    pub fn clear(&self) -> usize {
        self.clear_detached().0
    }

    pub fn clear_detached(&self) -> (usize, Vec<Box<dyn std::any::Any + Send>>) {
        let (drained_scores, drained_nodes, drained_free, removed) = {
            let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
            let removed = guard.scores.len();
            let scores = std::mem::take(&mut guard.scores);
            let nodes = if guard.nodes.len() > 1 || guard.nodes.capacity() > 1 {
                std::mem::replace(&mut guard.nodes, vec![TreapNode::sentinel()])
            } else {
                Vec::new()
            };
            let free_list = std::mem::take(&mut guard.free_list);
            guard.root = NONE;
            guard.payload_bytes = 0;
            for s in self.score_shards.iter() {
                s.0.write().unwrap_or_else(|e| e.into_inner()).clear();
            }
            self.used_bytes.0.store(0, AtomicOrdering::Release);
            self.entry_count.0.store(0, AtomicOrdering::Release);
            (scores, nodes, free_list, removed)
        };
        if drained_scores.capacity() == 0 && drained_nodes.capacity() == 0 {
            return (0, Vec::new());
        }
        (
            removed,
            vec![Box::new((drained_scores, drained_nodes, drained_free))],
        )
    }
}

fn error_msg(e: Error) -> String {
    match e {
        Error::Full => "table entry limit reached",
        Error::ByteLimit => "table byte limit reached",
        Error::VersionExhausted => "table revisions exhausted",
        Error::Overflow => "table counter overflow",
        Error::InvalidCounter => "invalid counter",
    }
    .into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_increment_preserves_both_score_indexes() {
        let table = ZSetTable::new(2, 64);
        table.zadd(b"a", f64::INFINITY).unwrap();
        table.zadd(b"b", -0.0).unwrap();
        assert!(table.zincrby(b"a", f64::NEG_INFINITY).is_err());
        assert_eq!(table.zscore(b"a"), Some(f64::INFINITY));
        assert_eq!(table.zrank(b"a"), Some(1));
        assert_eq!(table.zscore(b"b").unwrap().to_bits(), 0);
        assert_eq!(table.zincrby(b"b", 2.0).unwrap(), 2.0);
        assert_eq!(table.zrank(b"b"), Some(0));
    }

    #[test]
    fn zset_leaderboard_ops_and_quotas() {
        let z = ZSetTable::new(16, 1024);
        assert!(z.zadd(b"alice", 100.0).unwrap());
        assert!(z.zadd(b"bob", 250.5).unwrap());
        assert!(z.zadd(b"carol", 180.0).unwrap());
        assert!(!z.zadd(b"alice", 200.0).unwrap());
        assert_eq!(z.len(), 3);
        assert_eq!(z.zscore(b"alice"), Some(200.0));
        assert_eq!(z.zincrby(b"carol", 100.0).unwrap(), 280.0);
        // Descending: carol(280), bob(250.5), alice(200)
        assert_eq!(z.zrevrank(b"carol"), Some(0));
        assert_eq!(z.zrevrank(b"bob"), Some(1));
        assert_eq!(z.zrevrank(b"alice"), Some(2));
        assert_eq!(z.zrank(b"alice"), Some(0));

        let top2 = z.zrevrange(0, 1, 10);
        assert_eq!(top2.len(), 2);
        assert_eq!(&*top2[0].0, b"carol");
        assert_eq!(&*top2[1].0, b"bob");

        let mid = z.zrange_by_score(190.0, 260.0, 10).unwrap();
        assert_eq!(mid.len(), 2);
        assert_eq!(&*mid[0].0, b"alice");
        assert_eq!(&*mid[1].0, b"bob");

        assert!(z.zrem(b"bob"));
        assert_eq!(z.len(), 2);
        assert!(z.zadd(b"nan_test", f64::NAN).is_err());
        assert_eq!(z.clear(), 2);
        assert_eq!(z.used_bytes(), 0);
    }

    #[test]
    fn zset_order_statistic_treap_large_rank_and_slice_accuracy() {
        let n = 2000usize;
        let z = ZSetTable::new(n * 2, 1024 * 1024);
        for i in 0..n {
            let k = format!("player:{i:05}");
            // Distinct scores in shuffled order
            let score = ((i * 7919) % n) as f64;
            assert!(z.zadd(k.as_bytes(), score).unwrap());
        }
        assert_eq!(z.len(), n);
        for i in 0..n {
            let k = format!("player:{i:05}");
            let expected_asc = (i * 7919) % n;
            assert_eq!(z.zrank(k.as_bytes()), Some(expected_asc));
            assert_eq!(z.zrevrank(k.as_bytes()), Some(n - 1 - expected_asc));
        }
        let slice = z.zrange(500, 509, 20);
        assert_eq!(slice.len(), 10);
        for (offset, (_, score)) in slice.iter().enumerate() {
            assert_eq!(*score, (500 + offset) as f64);
        }
        let rev_slice = z.zrevrange(0, 9, 20);
        assert_eq!(rev_slice.len(), 10);
        for (offset, (_, score)) in rev_slice.iter().enumerate() {
            assert_eq!(*score, (n - 1 - offset) as f64);
        }
    }

    #[test]
    fn aud09_per_table_seed_and_randomized_differential_against_btreeset() {
        use std::collections::{BTreeSet, HashMap as StdMap};
        let z = ZSetTable::new(4096, 1024 * 1024);
        let z_other = ZSetTable::new(16, 1024);
        let s1 = z.inner.read().unwrap().rng_state;
        let s2 = z_other.inner.read().unwrap().rng_state;
        assert_ne!(s1, 0);
        assert_ne!(s2, 0);

        let mut ref_scores: StdMap<Vec<u8>, f64> = StdMap::new();
        let mut ref_order: BTreeSet<(OrderedScore, Vec<u8>)> = BTreeSet::new();
        let mut rng: u64 = 0xfeed_face_cafe_beef;
        let mut next_u64 = || {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            rng
        };

        for step in 0..1500usize {
            let id = (next_u64() % 200) as usize;
            let key = format!("player:{id:03}").into_bytes();
            let op = next_u64() % 10;
            if op < 7 {
                // Include frequent duplicate scores to stress tie-breaking by member bytes.
                let score = ((next_u64() % 40) as f64) - 10.0;
                z.zadd(&key, score).unwrap();
                if let Some(old) = ref_scores.insert(key.clone(), score) {
                    ref_order.remove(&(OrderedScore(old), key.clone()));
                }
                ref_order.insert((OrderedScore(score), key));
            } else {
                let removed_z = z.zrem(&key);
                let removed_ref = if let Some(old) = ref_scores.remove(&key) {
                    ref_order.remove(&(OrderedScore(old), key));
                    true
                } else {
                    false
                };
                assert_eq!(removed_z, removed_ref, "step {step}");
            }
            assert_eq!(z.len(), ref_order.len(), "step {step}");
            if step % 150 == 0 && !ref_order.is_empty() {
                let expected_asc: Vec<(Vec<u8>, f64)> =
                    ref_order.iter().map(|(s, m)| (m.clone(), s.0)).collect();
                let actual_asc: Vec<(Vec<u8>, f64)> = z
                    .zrange(0, expected_asc.len(), usize::MAX)
                    .into_iter()
                    .map(|(m, s)| (m.to_vec(), s))
                    .collect();
                assert_eq!(actual_asc, expected_asc, "zrange mismatch at step {step}");

                let mut expected_desc = expected_asc.clone();
                expected_desc.reverse();
                let actual_desc: Vec<(Vec<u8>, f64)> = z
                    .zrevrange(0, expected_desc.len(), usize::MAX)
                    .into_iter()
                    .map(|(m, s)| (m.to_vec(), s))
                    .collect();
                assert_eq!(
                    actual_desc, expected_desc,
                    "zrevrange mismatch at step {step}"
                );

                for (rank, (m, _)) in expected_asc.iter().enumerate() {
                    assert_eq!(z.zrank(m), Some(rank), "zrank mismatch at step {step}");
                }
            }
        }
    }

    #[test]
    fn zrange_and_by_score_for_each_match_materialized() {
        let t = ZSetTable::new(1024, 1024 * 1024);
        for i in 0..64u64 {
            let member = format!("member-with-long-payload-{i:04}");
            assert!(t.zadd(member.as_bytes(), (i % 17) as f64 * 1.5).unwrap());
        }
        let expected_asc = t.zrange(5, 30, 100);
        let mut got_asc = Vec::new();
        let n_asc = t.zrange_for_each::<()>(5, 30, 100, false, |m, s| {
            got_asc.push((m.to_arc(), s));
            Ok(())
        }).unwrap();
        assert_eq!(n_asc, expected_asc.len());
        assert_eq!(got_asc, expected_asc);

        let expected_desc = t.zrevrange(3, 25, 100);
        let mut got_desc = Vec::new();
        let n_desc = t.zrange_for_each::<()>(3, 25, 100, true, |m, s| {
            got_desc.push((m.to_arc(), s));
            Ok(())
        }).unwrap();
        assert_eq!(n_desc, expected_desc.len());
        assert_eq!(got_desc, expected_desc);

        let expected_score = t.zrange_by_score(3.0, 12.0, 20).unwrap();
        let mut got_score = Vec::new();
        let n_score = t.zrange_by_score_for_each::<()>(3.0, 12.0, 20, |m, s| {
            got_score.push((m.to_arc(), s));
            Ok(())
        }).unwrap();
        assert_eq!(n_score, expected_score.len());
        assert_eq!(got_score, expected_score);
    }

    #[test]
    fn zincrby_in_place_and_cross_neighbor_updates_preserve_order() {
        use std::collections::{BTreeSet, HashMap as StdMap};
        let z = ZSetTable::new(2048, 1024 * 1024);
        let mut ref_scores: StdMap<Vec<u8>, f64> = StdMap::new();
        let mut ref_order: BTreeSet<(OrderedScore, Vec<u8>)> = BTreeSet::new();

        for i in 1..=128u64 {
            let key = i.to_be_bytes().to_vec();
            let score = i as f64;
            assert!(z.zadd(&key, score).unwrap());
            ref_scores.insert(key.clone(), score);
            ref_order.insert((OrderedScore(score), key));
        }

        // Order-preserving +1.0 sweep (tie-broken by big-endian member bytes):
        // hits the in-place fast path on every single member.
        for i in 1..=128u64 {
            let key = i.to_be_bytes().to_vec();
            let old = ref_scores[&key];
            let updated = z.zincrby(&key, 1.0).unwrap();
            assert_eq!(updated, old + 1.0);
            ref_order.remove(&(OrderedScore(old), key.clone()));
            ref_scores.insert(key.clone(), updated);
            ref_order.insert((OrderedScore(updated), key));
        }

        // Order-preserving -0.25 reverse sweep (decreasing in-place path).
        for i in (1..=128u64).rev() {
            let key = i.to_be_bytes().to_vec();
            let old = ref_scores[&key];
            let updated = z.zincrby(&key, -0.25).unwrap();
            assert_eq!(updated, old - 0.25);
            ref_order.remove(&(OrderedScore(old), key.clone()));
            ref_scores.insert(key.clone(), updated);
            ref_order.insert((OrderedScore(updated), key));
        }

        // Mixed small (in-place) and large (cross-neighbor) +/- deltas.
        let deltas = [0.1, -0.1, 15.0, -30.0, 0.0, 0.5, -0.5, 64.0, -64.0];
        for (step, &delta) in deltas.iter().cycle().take(256).enumerate() {
            let i = ((step * 17) % 128 + 1) as u64;
            let key = i.to_be_bytes().to_vec();
            let old = ref_scores[&key];
            let updated = z.zincrby(&key, delta).unwrap();
            assert_eq!(updated, old + delta);
            ref_order.remove(&(OrderedScore(old), key.clone()));
            ref_scores.insert(key.clone(), updated);
            ref_order.insert((OrderedScore(updated), key));
        }

        let expected: Vec<(Vec<u8>, f64)> =
            ref_order.iter().map(|(s, m)| (m.clone(), s.0)).collect();
        let actual: Vec<(Vec<u8>, f64)> = z
            .zrange(0, expected.len(), usize::MAX)
            .into_iter()
            .map(|(m, s)| (m.to_vec(), s))
            .collect();
        assert_eq!(actual, expected);
        for (rank, (m, _)) in expected.iter().enumerate() {
            assert_eq!(z.zrank(m), Some(rank));
        }
    }

    #[test]
    fn zset_concurrent_add_remove_and_tie_score_lexicographical_order() {
        use std::sync::Arc;
        let z = Arc::new(ZSetTable::new(10_000, 10 * 1024 * 1024));
        let mut handles = Vec::new();
        for t in 0..4usize {
            let zc = Arc::clone(&z);
            handles.push(std::thread::spawn(move || {
                for i in 0..200usize {
                    let key = format!("m_{t}_{i:03}");
                    // Force many tied scores across threads.
                    let score = (i % 10) as f64;
                    zc.zadd(key.as_bytes(), score).unwrap();
                    if i % 4 == 0 {
                        zc.zrem(key.as_bytes());
                    }
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        // Each thread inserted 200 and removed 50 -> 150 * 4 = 600 live members.
        assert_eq!(z.len(), 600);
        let all = z.zrange(0, 600, usize::MAX);
        assert_eq!(all.len(), 600);
        // Verify strict ascending (score, member) order on all ties.
        for w in all.windows(2) {
            let (m0, s0) = &w[0];
            let (m1, s1) = &w[1];
            assert!(
                s0 < s1 || (s0 == s1 && m0.as_ref() < m1.as_ref()),
                "tie-order violation: ({:?}, {}) vs ({:?}, {})",
                m0, s0, m1, s1
            );
        }
    }
}
