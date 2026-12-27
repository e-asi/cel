//! Prefix-accelerated slab-allocated B+Tree for `OrderedSetTable`.
//!
//! Stores 8-byte big-endian key prefixes contiguously at the start of every node
//! (`[u64; CAP]`) so branchless binary search runs in pure 64-bit register
//! comparisons and touches `SmallBytes` only on prefix ties. Keys and values use
//! `MaybeUninit` + `ptr::copy` shifts for zero-overhead node initialization and
//! fast sequential insert/delete.

use crate::small_bytes::SmallBytes;
use crate::snapshots::Row;
use std::cmp::Ordering;
use std::mem::MaybeUninit;
use std::ptr;

const LEAF_CAP: usize = 16;
const INTERNAL_CAP: usize = 32;
const MAX_HEIGHT: usize = 16;
const NONE: u32 = u32::MAX;

#[inline(always)]
pub(crate) fn key_prefix_at(k: &[u8], skip: usize) -> u64 {
    let rem = if skip < k.len() { &k[skip..] } else { &[] };
    if rem.len() >= 8 {
        u64::from_be_bytes(rem[..8].try_into().unwrap())
    } else {
        let mut buf = [0u8; 8];
        buf[..rem.len()].copy_from_slice(rem);
        u64::from_be_bytes(buf)
    }
}

#[inline(always)]
fn common_prefix_len(a: &[u8], b: &[u8]) -> usize {
    let n = a.len().min(b.len());
    let mut i = 0usize;
    while i + 8 <= n {
        let wa = u64::from_be_bytes(a[i..i + 8].try_into().unwrap());
        let wb = u64::from_be_bytes(b[i..i + 8].try_into().unwrap());
        if wa != wb {
            return i + ((wa ^ wb).leading_zeros() as usize >> 3);
        }
        i += 8;
    }
    while i < n && a[i] == b[i] {
        i += 1;
    }
    i
}

struct LeafNode {
    prefixes: [u64; LEAF_CAP],
    len: u16,
    lcp_len: u16,
    next: u32,
    prev: u32,
    keys: [MaybeUninit<SmallBytes>; LEAF_CAP],
    vals: [MaybeUninit<Row>; LEAF_CAP],
}

impl Drop for LeafNode {
    fn drop(&mut self) {
        let len = self.len as usize;
        for i in 0..len {
            // SAFETY: slots `0..self.len` are initialized.
            unsafe {
                self.keys[i].assume_init_drop();
                self.vals[i].assume_init_drop();
            }
        }
    }
}

impl LeafNode {
    #[inline]
    fn new() -> Self {
        Self {
            prefixes: [0u64; LEAF_CAP],
            len: 0,
            lcp_len: 0,
            next: NONE,
            prev: NONE,
            keys: [const { MaybeUninit::uninit() }; LEAF_CAP],
            vals: [const { MaybeUninit::uninit() }; LEAF_CAP],
        }
    }

    #[inline]
    fn recompute_all_prefixes(&mut self) {
        let len = self.len as usize;
        if len == 0 {
            self.lcp_len = 0;
            return;
        }
        let lcp = if len == 1 {
            0
        } else {
            common_prefix_len(self.key(0).as_slice(), self.key(len - 1).as_slice())
                .min(u16::MAX as usize)
        };
        self.lcp_len = lcp as u16;
        for i in 0..len {
            self.prefixes[i] = key_prefix_at(self.key(i).as_slice(), lcp);
        }
    }

    #[inline]
    fn refresh_after_insert(&mut self, pos: usize) {
        let len = self.len as usize;
        if len == 1 {
            self.lcp_len = 0;
            self.prefixes[0] = key_prefix_at(self.key(0).as_slice(), 0);
            return;
        }
        if len == 2 || pos == 0 || pos == len - 1 {
            let new_lcp = common_prefix_len(self.key(0).as_slice(), self.key(len - 1).as_slice())
                .min(u16::MAX as usize) as u16;
            if new_lcp != self.lcp_len {
                self.lcp_len = new_lcp;
                let skip = new_lcp as usize;
                for i in 0..len {
                    self.prefixes[i] = key_prefix_at(self.key(i).as_slice(), skip);
                }
                return;
            }
        }
        self.prefixes[pos] = key_prefix_at(self.key(pos).as_slice(), self.lcp_len as usize);
    }

    #[inline]
    fn refresh_after_remove(&mut self, pos: usize) {
        let len = self.len as usize;
        if len == 0 {
            self.lcp_len = 0;
            return;
        }
        if len == 1 {
            if self.lcp_len != 0 {
                self.lcp_len = 0;
                self.prefixes[0] = key_prefix_at(self.key(0).as_slice(), 0);
            }
            return;
        }
        if pos == 0 || pos == len {
            let new_lcp = common_prefix_len(self.key(0).as_slice(), self.key(len - 1).as_slice())
                .min(u16::MAX as usize) as u16;
            if new_lcp != self.lcp_len {
                self.lcp_len = new_lcp;
                let skip = new_lcp as usize;
                for i in 0..len {
                    self.prefixes[i] = key_prefix_at(self.key(i).as_slice(), skip);
                }
            }
        }
    }

    #[inline(always)]
    fn key_gt(&self, idx: usize, bound: &[u8]) -> bool {
        let lcp = self.lcp_len as usize;
        if lcp > 0 {
            let anchor = &self.key(0).as_slice()[..lcp];
            let b_head = &bound[..bound.len().min(lcp)];
            match b_head.cmp(anchor) {
                Ordering::Less => return true,
                Ordering::Greater => return false,
                Ordering::Equal => {}
            }
        }
        let bp = key_prefix_at(bound, lcp);
        let p = self.prefixes[idx];
        if p != bp {
            p > bp
        } else {
            self.key(idx).cmp_slice(bound) == Ordering::Greater
        }
    }

    #[inline(always)]
    fn key(&self, idx: usize) -> &SmallBytes {
        debug_assert!(idx < self.len as usize);
        // SAFETY: `idx < self.len`.
        unsafe { self.keys[idx].assume_init_ref() }
    }

    #[inline(always)]
    fn val(&self, idx: usize) -> &Row {
        debug_assert!(idx < self.len as usize);
        // SAFETY: `idx < self.len`.
        unsafe { self.vals[idx].assume_init_ref() }
    }

    #[inline(always)]
    fn val_mut(&mut self, idx: usize) -> &mut Row {
        debug_assert!(idx < self.len as usize);
        // SAFETY: `idx < self.len`.
        unsafe { self.vals[idx].assume_init_mut() }
    }

    /// P0-7: Three-way anchor prefix pre-check against `keys[0][..lcp_len]` followed by
    /// `prefixes` binary search on `[lcp_len..lcp_len+8]`.
    #[inline(always)]
    fn search(&self, key: &[u8]) -> Result<usize, usize> {
        let len = self.len as usize;
        if len == 0 {
            return Err(0);
        }
        let lcp = self.lcp_len as usize;
        if lcp > 0 {
            let anchor = &self.key(0).as_slice()[..lcp];
            let q_head = &key[..key.len().min(lcp)];
            match q_head.cmp(anchor) {
                Ordering::Less => return Err(0),
                Ordering::Greater => return Err(len),
                Ordering::Equal => {}
            }
        }
        let kp = key_prefix_at(key, lcp);
        let mut lo = 0usize;
        let mut hi = len;
        // Branchless lower_bound on contiguous u64 post-LCP prefixes.
        while lo < hi {
            let mid = (lo + hi) >> 1;
            if self.prefixes[mid] < kp {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        while lo < len && self.prefixes[lo] == kp {
            match self.key(lo).cmp_slice(key) {
                Ordering::Less => lo += 1,
                Ordering::Equal => return Ok(lo),
                Ordering::Greater => return Err(lo),
            }
        }
        Err(lo)
    }

    /// Insert `(key, row)` at `pos` when `self.len < LEAF_CAP`.
    #[inline]
    fn insert_at(&mut self, pos: usize, key: SmallBytes, row: Row) {
        let len = self.len as usize;
        debug_assert!(len < LEAF_CAP && pos <= len);
        let tail = len - pos;
        if tail > 0 {
            // SAFETY: `pos + tail == len < LEAF_CAP`, ranges are within bounds.
            unsafe {
                ptr::copy(
                    self.prefixes.as_ptr().add(pos),
                    self.prefixes.as_mut_ptr().add(pos + 1),
                    tail,
                );
                ptr::copy(
                    self.keys.as_ptr().add(pos),
                    self.keys.as_mut_ptr().add(pos + 1),
                    tail,
                );
                ptr::copy(
                    self.vals.as_ptr().add(pos),
                    self.vals.as_mut_ptr().add(pos + 1),
                    tail,
                );
            }
        }
        self.keys[pos].write(key);
        self.vals[pos].write(row);
        self.len = (len + 1) as u16;
        self.refresh_after_insert(pos);
    }

    /// Remove and return entry at `pos`.
    #[inline]
    fn remove_at(&mut self, pos: usize) -> (SmallBytes, Row) {
        let len = self.len as usize;
        debug_assert!(pos < len);
        // SAFETY: `pos < len` is initialized; shifted slots replace it and `len` is decremented.
        let out = unsafe {
            let k = self.keys[pos].assume_init_read();
            let v = self.vals[pos].assume_init_read();
            let tail = len - 1 - pos;
            if tail > 0 {
                ptr::copy(
                    self.prefixes.as_ptr().add(pos + 1),
                    self.prefixes.as_mut_ptr().add(pos),
                    tail,
                );
                ptr::copy(
                    self.keys.as_ptr().add(pos + 1),
                    self.keys.as_mut_ptr().add(pos),
                    tail,
                );
                ptr::copy(
                    self.vals.as_ptr().add(pos + 1),
                    self.vals.as_mut_ptr().add(pos),
                    tail,
                );
            }
            self.len = (len - 1) as u16;
            (k, v)
        };
        self.refresh_after_remove(pos);
        out
    }
}

struct InternalNode {
    prefixes: [u64; INTERNAL_CAP],
    len: u16,
    lcp_len: u16,
    children: [u32; INTERNAL_CAP + 1],
    keys: [MaybeUninit<SmallBytes>; INTERNAL_CAP],
}

impl Drop for InternalNode {
    fn drop(&mut self) {
        let len = self.len as usize;
        for key in &mut self.keys[..len] {
            // SAFETY: slots `0..self.len` are initialized.
            unsafe {
                key.assume_init_drop();
            }
        }
    }
}

impl InternalNode {
    #[inline]
    fn new() -> Self {
        Self {
            prefixes: [0u64; INTERNAL_CAP],
            len: 0,
            lcp_len: 0,
            children: [NONE; INTERNAL_CAP + 1],
            keys: [const { MaybeUninit::uninit() }; INTERNAL_CAP],
        }
    }

    #[inline(always)]
    fn key(&self, idx: usize) -> &SmallBytes {
        debug_assert!(idx < self.len as usize);
        // SAFETY: `idx < self.len`.
        unsafe { self.keys[idx].assume_init_ref() }
    }

    #[inline]
    fn recompute_all_prefixes(&mut self) {
        let len = self.len as usize;
        if len == 0 {
            self.lcp_len = 0;
            return;
        }
        let lcp = if len == 1 {
            0
        } else {
            common_prefix_len(self.key(0).as_slice(), self.key(len - 1).as_slice())
                .min(u16::MAX as usize)
        };
        self.lcp_len = lcp as u16;
        for i in 0..len {
            self.prefixes[i] = key_prefix_at(self.key(i).as_slice(), lcp);
        }
    }

    #[inline]
    fn refresh_after_insert(&mut self, pos: usize) {
        let len = self.len as usize;
        if len == 1 {
            self.lcp_len = 0;
            self.prefixes[0] = key_prefix_at(self.key(0).as_slice(), 0);
            return;
        }
        if len == 2 || pos == 0 || pos == len - 1 {
            let new_lcp = common_prefix_len(self.key(0).as_slice(), self.key(len - 1).as_slice())
                .min(u16::MAX as usize) as u16;
            if new_lcp != self.lcp_len {
                self.lcp_len = new_lcp;
                let skip = new_lcp as usize;
                for i in 0..len {
                    self.prefixes[i] = key_prefix_at(self.key(i).as_slice(), skip);
                }
                return;
            }
        }
        self.prefixes[pos] = key_prefix_at(self.key(pos).as_slice(), self.lcp_len as usize);
    }

    #[inline]
    fn refresh_after_remove(&mut self, pos: usize) {
        let len = self.len as usize;
        if len == 0 {
            self.lcp_len = 0;
            return;
        }
        if len == 1 {
            if self.lcp_len != 0 {
                self.lcp_len = 0;
                self.prefixes[0] = key_prefix_at(self.key(0).as_slice(), 0);
            }
            return;
        }
        if pos == 0 || pos == len {
            let new_lcp = common_prefix_len(self.key(0).as_slice(), self.key(len - 1).as_slice())
                .min(u16::MAX as usize) as u16;
            if new_lcp != self.lcp_len {
                self.lcp_len = new_lcp;
                let skip = new_lcp as usize;
                for i in 0..len {
                    self.prefixes[i] = key_prefix_at(self.key(i).as_slice(), skip);
                }
            }
        }
    }

    /// Returns child index `c` in `0..=self.len` such that all keys `< keys[c]`
    /// and `>= keys[c - 1]` route to `children[c]`.
    #[inline(always)]
    fn search_child(&self, key: &[u8]) -> usize {
        let len = self.len as usize;
        if len == 0 {
            return 0;
        }
        let lcp = self.lcp_len as usize;
        if lcp > 0 {
            let anchor = &self.key(0).as_slice()[..lcp];
            let q_head = &key[..key.len().min(lcp)];
            match q_head.cmp(anchor) {
                Ordering::Less => return 0,
                Ordering::Greater => return len,
                Ordering::Equal => {}
            }
        }
        let kp = key_prefix_at(key, lcp);
        let mut lo = 0usize;
        let mut hi = len;
        while lo < hi {
            let mid = (lo + hi) >> 1;
            if self.prefixes[mid] < kp {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        while lo < len
            && self.prefixes[lo] == kp
            && self.key(lo).cmp_slice(key) != Ordering::Greater
        {
            lo += 1;
        }
        lo
    }

    /// Insert separator `key` at `pos` and `right_child` at `pos + 1`
    /// when `self.len < INTERNAL_CAP`.
    #[inline]
    fn insert_at(&mut self, pos: usize, key: SmallBytes, right_child: u32) {
        let len = self.len as usize;
        debug_assert!(len < INTERNAL_CAP && pos <= len);
        let tail = len - pos;
        if tail > 0 {
            // SAFETY: `pos + tail == len < INTERNAL_CAP`.
            unsafe {
                ptr::copy(
                    self.prefixes.as_ptr().add(pos),
                    self.prefixes.as_mut_ptr().add(pos + 1),
                    tail,
                );
                ptr::copy(
                    self.keys.as_ptr().add(pos),
                    self.keys.as_mut_ptr().add(pos + 1),
                    tail,
                );
                ptr::copy(
                    self.children.as_ptr().add(pos + 1),
                    self.children.as_mut_ptr().add(pos + 2),
                    tail,
                );
            }
        }
        self.keys[pos].write(key);
        self.children[pos + 1] = right_child;
        self.len = (len + 1) as u16;
        self.refresh_after_insert(pos);
    }

    /// Remove child at `child_pos` when `self.len > 0` (at least 2 children).
    #[inline]
    fn remove_child(&mut self, child_pos: usize) {
        let len = self.len as usize;
        debug_assert!(len > 0 && child_pos <= len);
        let key_pos = if child_pos == 0 { 0 } else { child_pos - 1 };
        // SAFETY: `key_pos < len` is initialized; shifted slots replace it and `len` is decremented.
        unsafe {
            self.keys[key_pos].assume_init_drop();
            let key_tail = len - 1 - key_pos;
            if key_tail > 0 {
                ptr::copy(
                    self.prefixes.as_ptr().add(key_pos + 1),
                    self.prefixes.as_mut_ptr().add(key_pos),
                    key_tail,
                );
                ptr::copy(
                    self.keys.as_ptr().add(key_pos + 1),
                    self.keys.as_mut_ptr().add(key_pos),
                    key_tail,
                );
            }
            let child_tail = len - child_pos;
            if child_tail > 0 {
                ptr::copy(
                    self.children.as_ptr().add(child_pos + 1),
                    self.children.as_mut_ptr().add(child_pos),
                    child_tail,
                );
            }
            self.children[len] = NONE;
            self.len = (len - 1) as u16;
        }
        self.refresh_after_remove(key_pos);
    }
}

pub(crate) struct BPlusTree {
    leaves: Vec<LeafNode>,
    internals: Vec<InternalNode>,
    free_leaves: Vec<u32>,
    free_internals: Vec<u32>,
    root: u32,
    head_leaf: u32,
    tail_leaf: u32,
    len: usize,
    height: u8,
}

impl Default for BPlusTree {
    fn default() -> Self {
        Self::new()
    }
}

pub(crate) enum Entry<'a> {
    Occupied(OccupiedEntry<'a>),
    Vacant(VacantEntry<'a>),
}

pub(crate) struct OccupiedEntry<'a> {
    row: &'a mut Row,
}

impl<'a> OccupiedEntry<'a> {
    #[inline(always)]
    pub(crate) fn get_mut(&mut self) -> &mut Row {
        self.row
    }
}

pub(crate) struct VacantEntry<'a> {
    tree: &'a mut BPlusTree,
    leaf_idx: u32,
    pos: usize,
    path: [(u32, u8); MAX_HEIGHT],
    path_len: usize,
}

impl<'a> VacantEntry<'a> {
    #[inline]
    pub(crate) fn insert(self, key: SmallBytes, row: Row) {
        self.tree.insert_at_vacant(
            key,
            row,
            self.leaf_idx,
            self.pos,
            &self.path[..self.path_len],
        );
    }
}

impl BPlusTree {
    pub(crate) fn new() -> Self {
        Self {
            leaves: Vec::new(),
            internals: Vec::new(),
            free_leaves: Vec::new(),
            free_internals: Vec::new(),
            root: NONE,
            head_leaf: NONE,
            tail_leaf: NONE,
            len: 0,
            height: 0,
        }
    }

    #[inline(always)]
    pub(crate) fn len(&self) -> usize {
        self.len
    }

    #[inline(always)]
    pub(crate) fn is_empty(&self) -> bool {
        self.len == 0
    }

    #[inline]
    fn alloc_leaf(&mut self) -> u32 {
        if let Some(idx) = self.free_leaves.pop() {
            let leaf = &mut self.leaves[idx as usize];
            debug_assert_eq!(leaf.len, 0);
            leaf.lcp_len = 0;
            leaf.next = NONE;
            leaf.prev = NONE;
            idx
        } else {
            let idx = self.leaves.len() as u32;
            self.leaves.push(LeafNode::new());
            idx
        }
    }

    #[inline]
    fn alloc_internal(&mut self) -> u32 {
        if let Some(idx) = self.free_internals.pop() {
            let node = &mut self.internals[idx as usize];
            debug_assert_eq!(node.len, 0);
            node.lcp_len = 0;
            idx
        } else {
            let idx = self.internals.len() as u32;
            self.internals.push(InternalNode::new());
            idx
        }
    }

    #[inline(always)]
    fn find_leaf(&self, key: &[u8]) -> u32 {
        let mut cur = self.root;
        let mut level = self.height;
        while level > 1 {
            let node = &self.internals[cur as usize];
            let child_pos = node.search_child(key);
            cur = node.children[child_pos];
            level -= 1;
        }
        cur
    }

    #[inline(always)]
    fn find_leaf_with_path(
        &self,
        key: &[u8],
        path: &mut [(u32, u8); MAX_HEIGHT],
    ) -> (u32, usize) {
        let mut cur = self.root;
        let mut level = self.height;
        let mut depth = 0usize;
        while level > 1 {
            let node = &self.internals[cur as usize];
            let child_pos = node.search_child(key);
            path[depth] = (cur, child_pos as u8);
            depth += 1;
            cur = node.children[child_pos];
            level -= 1;
        }
        (cur, depth)
    }

    #[inline]
    pub(crate) fn contains_key(&self, key: &[u8]) -> bool {
        if self.height == 0 {
            return false;
        }
        let leaf_idx = self.find_leaf(key);
        self.leaves[leaf_idx as usize].search(key).is_ok()
    }

    #[inline]
    pub(crate) fn get(&self, key: &[u8]) -> Option<&Row> {
        if self.height == 0 {
            return None;
        }
        let leaf_idx = self.find_leaf(key);
        let leaf = &self.leaves[leaf_idx as usize];
        match leaf.search(key) {
            Ok(pos) => Some(leaf.val(pos)),
            Err(_) => None,
        }
    }

    #[inline]
    pub(crate) fn get_mut(&mut self, key: &[u8]) -> Option<&mut Row> {
        if self.height == 0 {
            return None;
        }
        let leaf_idx = self.find_leaf(key);
        let leaf = &mut self.leaves[leaf_idx as usize];
        match leaf.search(key) {
            Ok(pos) => Some(leaf.val_mut(pos)),
            Err(_) => None,
        }
    }

    /// Lookup `key` once for either in-place mutation (`Occupied`) or zero-research
    /// insertion (`Vacant`). Never constructs a `SmallBytes` key on lookup/update.
    #[inline]
    pub(crate) fn entry<'a>(&'a mut self, key: &[u8]) -> Entry<'a> {
        if self.height == 0 {
            return Entry::Vacant(VacantEntry {
                tree: self,
                leaf_idx: NONE,
                pos: 0,
                path: [(0, 0); MAX_HEIGHT],
                path_len: 0,
            });
        }
        let mut path = [(0u32, 0u8); MAX_HEIGHT];
        let (leaf_idx, path_len) = self.find_leaf_with_path(key, &mut path);
        match self.leaves[leaf_idx as usize].search(key) {
            Ok(pos) => Entry::Occupied(OccupiedEntry {
                row: self.leaves[leaf_idx as usize].val_mut(pos),
            }),
            Err(pos) => Entry::Vacant(VacantEntry {
                tree: self,
                leaf_idx,
                pos,
                path,
                path_len,
            }),
        }
    }

    fn insert_at_vacant(
        &mut self,
        key: SmallBytes,
        row: Row,
        leaf_idx: u32,
        pos: usize,
        path: &[(u32, u8)],
    ) {
        if leaf_idx == NONE {
            let idx = self.alloc_leaf();
            let leaf = &mut self.leaves[idx as usize];
            leaf.lcp_len = 0;
            leaf.prefixes[0] = key_prefix_at(key.as_slice(), 0);
            leaf.keys[0].write(key);
            leaf.vals[0].write(row);
            leaf.len = 1;
            self.root = idx;
            self.head_leaf = idx;
            self.tail_leaf = idx;
            self.height = 1;
            self.len = 1;
            return;
        }
        if (self.leaves[leaf_idx as usize].len as usize) < LEAF_CAP {
            self.leaves[leaf_idx as usize].insert_at(pos, key, row);
            self.len += 1;
            return;
        }
        // Split full leaf: right-edge sequential append keeps `left` at 100% fill
        // instead of 50/50, halving leaf memory on sequential loads.
        let right_idx = self.alloc_leaf();
        let old_next = self.leaves[leaf_idx as usize].next;
        let right_edge_append = pos == LEAF_CAP && old_next == NONE;
        let mid = if right_edge_append { LEAF_CAP } else { LEAF_CAP / 2 };
        let move_count = LEAF_CAP - mid;
        let (left, right) = if leaf_idx < right_idx {
            let (a, b) = self.leaves.split_at_mut(right_idx as usize);
            (&mut a[leaf_idx as usize], &mut b[0])
        } else {
            let (a, b) = self.leaves.split_at_mut(leaf_idx as usize);
            (&mut b[0], &mut a[right_idx as usize])
        };
        if move_count > 0 {
            // SAFETY: `left` and `right` are disjoint leaves; slots `mid..LEAF_CAP` are initialized
            // in `left` and transferred to `right[0..move_count]` as `left.len` becomes `mid`.
            unsafe {
                ptr::copy_nonoverlapping(
                    left.prefixes.as_ptr().add(mid),
                    right.prefixes.as_mut_ptr(),
                    move_count,
                );
                ptr::copy_nonoverlapping(
                    left.keys.as_ptr().add(mid),
                    right.keys.as_mut_ptr(),
                    move_count,
                );
                ptr::copy_nonoverlapping(
                    left.vals.as_ptr().add(mid),
                    right.vals.as_mut_ptr(),
                    move_count,
                );
            }
        }
        left.len = mid as u16;
        right.len = move_count as u16;
        right.prev = leaf_idx;
        right.next = old_next;
        left.next = right_idx;
        left.recompute_all_prefixes();
        right.recompute_all_prefixes();
        if !right_edge_append && pos <= mid {
            left.insert_at(pos, key, row);
        } else {
            right.insert_at(pos - mid, key, row);
        }
        let mut promo_k = right.key(0).clone();
        if old_next != NONE {
            self.leaves[old_next as usize].prev = right_idx;
        } else {
            self.tail_leaf = right_idx;
        }
        self.len += 1;

        // Propagate split up internal levels
        let mut new_right = right_idx;
        let mut depth = path.len();
        while depth > 0 {
            depth -= 1;
            let (parent_idx, child_pos) = path[depth];
            let ins_pos = child_pos as usize;
            if (self.internals[parent_idx as usize].len as usize) < INTERNAL_CAP {
                self.internals[parent_idx as usize].insert_at(ins_pos, promo_k, new_right);
                return;
            }
            // Split full internal node (32 + 1 = 33 keys -> 16 left + 1 promoted + 16 right)
            let right_int_idx = self.alloc_internal();
            let mut tmp_k = [const { MaybeUninit::<SmallBytes>::uninit() }; INTERNAL_CAP + 1];
            let mut tmp_c = [NONE; INTERNAL_CAP + 2];
            // SAFETY: all `0..INTERNAL_CAP` keys of `left` are moved out into `tmp_k`, then
            // partitioned cleanly into `left` (`0..split_mid`), `promo_k` (`split_mid`),
            // and `right` (`split_mid+1..=INTERNAL_CAP`), with LCP & prefixes recomputed per node.
            unsafe {
                {
                    let left = &mut self.internals[parent_idx as usize];
                    if ins_pos > 0 {
                        ptr::copy_nonoverlapping(left.keys.as_ptr(), tmp_k.as_mut_ptr(), ins_pos);
                    }
                    tmp_k[ins_pos].write(promo_k);
                    let rem = INTERNAL_CAP - ins_pos;
                    if rem > 0 {
                        ptr::copy_nonoverlapping(
                            left.keys.as_ptr().add(ins_pos),
                            tmp_k.as_mut_ptr().add(ins_pos + 1),
                            rem,
                        );
                    }
                    ptr::copy_nonoverlapping(left.children.as_ptr(), tmp_c.as_mut_ptr(), ins_pos + 1);
                    tmp_c[ins_pos + 1] = new_right;
                    ptr::copy_nonoverlapping(
                        left.children.as_ptr().add(ins_pos + 1),
                        tmp_c.as_mut_ptr().add(ins_pos + 2),
                        INTERNAL_CAP - ins_pos,
                    );
                    left.len = 0;
                    left.lcp_len = 0;
                }
                let split_mid = INTERNAL_CAP / 2; // 16
                {
                    let left = &mut self.internals[parent_idx as usize];
                    ptr::copy_nonoverlapping(tmp_k.as_ptr(), left.keys.as_mut_ptr(), split_mid);
                    ptr::copy_nonoverlapping(tmp_c.as_ptr(), left.children.as_mut_ptr(), split_mid + 1);
                    left.len = split_mid as u16;
                    left.recompute_all_prefixes();
                }
                promo_k = tmp_k[split_mid].assume_init_read();
                let right_keys = INTERNAL_CAP - split_mid; // 16
                {
                    let right = &mut self.internals[right_int_idx as usize];
                    ptr::copy_nonoverlapping(
                        tmp_k.as_ptr().add(split_mid + 1),
                        right.keys.as_mut_ptr(),
                        right_keys,
                    );
                    ptr::copy_nonoverlapping(
                        tmp_c.as_ptr().add(split_mid + 1),
                        right.children.as_mut_ptr(),
                        right_keys + 1,
                    );
                    right.len = right_keys as u16;
                    right.recompute_all_prefixes();
                }
            }
            new_right = right_int_idx;
        }

        // Root split: allocate new root internal node
        let new_root = self.alloc_internal();
        let old_root = self.root;
        let root_node = &mut self.internals[new_root as usize];
        root_node.lcp_len = 0;
        root_node.prefixes[0] = key_prefix_at(promo_k.as_slice(), 0);
        root_node.keys[0].write(promo_k);
        root_node.children[0] = old_root;
        root_node.children[1] = new_right;
        root_node.len = 1;
        self.root = new_root;
        self.height += 1;
    }

    pub(crate) fn remove_entry(&mut self, key: &[u8]) -> Option<(SmallBytes, Row)> {
        if self.height == 0 {
            return None;
        }
        let mut path = [(0u32, 0u8); MAX_HEIGHT];
        let (leaf_idx, path_len) = self.find_leaf_with_path(key, &mut path);
        let pos = self.leaves[leaf_idx as usize].search(key).ok()?;
        let removed = self.leaves[leaf_idx as usize].remove_at(pos);
        self.len -= 1;

        let leaf_len = self.leaves[leaf_idx as usize].len as usize;
        if leaf_len == 0 {
            self.unlink_empty_leaf(leaf_idx, &path[..path_len]);
        } else if path_len > 0 && leaf_len <= LEAF_CAP / 4 {
            self.try_merge_underfull_leaf(leaf_idx, &mut path[..path_len]);
        }
        Some(removed)
    }

    /// Merge an underfull leaf (`len <= LEAF_CAP / 4`) with an adjacent same-parent
    /// sibling when the combined occupancy stays `<= (LEAF_CAP * 3) / 4`, preventing
    /// long-term leaf fragmentation while preserving hysteresis against split-merge thrash.
    fn try_merge_underfull_leaf(&mut self, leaf_idx: u32, path: &mut [(u32, u8)]) {
        const MAX_MERGED: usize = (LEAF_CAP * 3) / 4;
        let last = path.len() - 1;
        let (parent_idx, child_pos) = path[last];
        let parent_len = self.internals[parent_idx as usize].len as usize;
        let cur_len = self.leaves[leaf_idx as usize].len as usize;

        // Prefer merging right sibling into `leaf_idx` (removes child_pos + 1 and separator child_pos).
        if (child_pos as usize) < parent_len {
            let right_idx = self.internals[parent_idx as usize].children[child_pos as usize + 1];
            let right_len = self.leaves[right_idx as usize].len as usize;
            if right_len > 0 && cur_len + right_len <= MAX_MERGED {
                debug_assert_ne!(leaf_idx, right_idx);
                // SAFETY: `leaf_idx != right_idx`, both in bounds of `self.leaves`, and
                // `cur_len + right_len <= MAX_MERGED < LEAF_CAP`.
                unsafe {
                    let base = self.leaves.as_mut_ptr();
                    let dst = &mut *base.add(leaf_idx as usize);
                    let src = &mut *base.add(right_idx as usize);
                    ptr::copy_nonoverlapping(
                        src.prefixes.as_ptr(),
                        dst.prefixes.as_mut_ptr().add(cur_len),
                        right_len,
                    );
                    ptr::copy_nonoverlapping(
                        src.keys.as_ptr(),
                        dst.keys.as_mut_ptr().add(cur_len),
                        right_len,
                    );
                    ptr::copy_nonoverlapping(
                        src.vals.as_ptr(),
                        dst.vals.as_mut_ptr().add(cur_len),
                        right_len,
                    );
                    dst.len = (cur_len + right_len) as u16;
                    src.len = 0;
                    src.lcp_len = 0;
                    dst.recompute_all_prefixes();
                }
                path[last] = (parent_idx, child_pos + 1);
                self.unlink_empty_leaf(right_idx, path);
                return;
            }
        }

        // Otherwise merge `leaf_idx` into its left sibling (removes child_pos and separator child_pos - 1).
        if child_pos > 0 {
            let left_idx = self.internals[parent_idx as usize].children[child_pos as usize - 1];
            let left_len = self.leaves[left_idx as usize].len as usize;
            if left_len > 0 && left_len + cur_len <= MAX_MERGED {
                debug_assert_ne!(left_idx, leaf_idx);
                // SAFETY: `left_idx != leaf_idx`, both in bounds of `self.leaves`, and
                // `left_len + cur_len <= MAX_MERGED < LEAF_CAP`.
                unsafe {
                    let base = self.leaves.as_mut_ptr();
                    let dst = &mut *base.add(left_idx as usize);
                    let src = &mut *base.add(leaf_idx as usize);
                    ptr::copy_nonoverlapping(
                        src.prefixes.as_ptr(),
                        dst.prefixes.as_mut_ptr().add(left_len),
                        cur_len,
                    );
                    ptr::copy_nonoverlapping(
                        src.keys.as_ptr(),
                        dst.keys.as_mut_ptr().add(left_len),
                        cur_len,
                    );
                    ptr::copy_nonoverlapping(
                        src.vals.as_ptr(),
                        dst.vals.as_mut_ptr().add(left_len),
                        cur_len,
                    );
                    dst.len = (left_len + cur_len) as u16;
                    src.len = 0;
                    src.lcp_len = 0;
                    dst.recompute_all_prefixes();
                }
                self.unlink_empty_leaf(leaf_idx, path);
            }
        }
    }

    fn unlink_empty_leaf(&mut self, leaf_idx: u32, path: &[(u32, u8)]) {
        let prev = self.leaves[leaf_idx as usize].prev;
        let next = self.leaves[leaf_idx as usize].next;
        if prev != NONE {
            self.leaves[prev as usize].next = next;
        } else {
            self.head_leaf = next;
        }
        if next != NONE {
            self.leaves[next as usize].prev = prev;
        } else {
            self.tail_leaf = prev;
        }
        self.leaves[leaf_idx as usize].prev = NONE;
        self.leaves[leaf_idx as usize].next = NONE;
        self.free_leaves.push(leaf_idx);

        if self.height == 1 {
            self.root = NONE;
            self.height = 0;
            return;
        }

        let mut depth = path.len();
        while depth > 0 {
            depth -= 1;
            let (parent_idx, child_pos) = path[depth];
            if self.internals[parent_idx as usize].len > 0 {
                self.internals[parent_idx as usize].remove_child(child_pos as usize);
                // Collapse single-child root internal node(s)
                while self.height > 1 && self.internals[self.root as usize].len == 0 {
                    let old_root = self.root;
                    let only_child = self.internals[old_root as usize].children[0];
                    self.internals[old_root as usize].children[0] = NONE;
                    self.free_internals.push(old_root);
                    self.root = only_child;
                    self.height -= 1;
                }
                return;
            }
            // Parent had only 1 child (now empty): free parent and continue upward
            self.internals[parent_idx as usize].children[0] = NONE;
            self.free_internals.push(parent_idx);
        }
        self.root = NONE;
        self.height = 0;
    }

    #[inline]
    pub(crate) fn first_key_value(&self) -> Option<(&SmallBytes, &Row)> {
        if self.head_leaf == NONE {
            return None;
        }
        let leaf = &self.leaves[self.head_leaf as usize];
        debug_assert!(leaf.len > 0);
        Some((leaf.key(0), leaf.val(0)))
    }

    #[inline]
    pub(crate) fn last_key_value(&self) -> Option<(&SmallBytes, &Row)> {
        if self.tail_leaf == NONE {
            return None;
        }
        let leaf = &self.leaves[self.tail_leaf as usize];
        debug_assert!(leaf.len > 0);
        let idx = leaf.len as usize - 1;
        Some((leaf.key(idx), leaf.val(idx)))
    }

    #[inline]
    pub(crate) fn iter(&self) -> Iter<'_> {
        Iter {
            tree: self,
            leaf: self.head_leaf,
            pos: 0,
        }
    }

    /// Forward iterator over all entries with key `> key` (exclusive).
    #[inline]
    pub(crate) fn range_after(&self, key: &[u8]) -> Iter<'_> {
        if self.height == 0 {
            return Iter { tree: self, leaf: NONE, pos: 0 };
        }
        let leaf_idx = self.find_leaf(key);
        let leaf = &self.leaves[leaf_idx as usize];
        let pos = match leaf.search(key) {
            Ok(i) => i + 1,
            Err(i) => i,
        };
        if pos < leaf.len as usize {
            Iter { tree: self, leaf: leaf_idx, pos }
        } else {
            Iter { tree: self, leaf: leaf.next, pos: 0 }
        }
    }

    /// Reverse iterator over all entries with key `< key` (exclusive).
    #[inline]
    pub(crate) fn range_before_rev(&self, key: &[u8]) -> RevIter<'_> {
        if self.height == 0 {
            return RevIter { tree: self, leaf: NONE, pos: 0 };
        }
        let leaf_idx = self.find_leaf(key);
        let leaf = &self.leaves[leaf_idx as usize];
        let idx = match leaf.search(key) {
            Ok(i) | Err(i) => i,
        };
        if idx > 0 {
            RevIter { tree: self, leaf: leaf_idx, pos: idx - 1 }
        } else if leaf.prev != NONE {
            let prev = leaf.prev;
            let plen = self.leaves[prev as usize].len as usize;
            RevIter { tree: self, leaf: prev, pos: plen - 1 }
        } else {
            RevIter { tree: self, leaf: NONE, pos: 0 }
        }
    }

    /// Forward iterator over all entries with key `>= start`.
    #[inline]
    pub(crate) fn range_from(&self, start: &[u8]) -> Iter<'_> {
        if self.height == 0 {
            return Iter { tree: self, leaf: NONE, pos: 0 };
        }
        let leaf_idx = self.find_leaf(start);
        let leaf = &self.leaves[leaf_idx as usize];
        let pos = match leaf.search(start) {
            Ok(i) | Err(i) => i,
        };
        if pos < leaf.len as usize {
            Iter { tree: self, leaf: leaf_idx, pos }
        } else {
            Iter { tree: self, leaf: leaf.next, pos: 0 }
        }
    }

    /// Forward iterator over all entries with `start <= key <= end`.
    #[inline]
    pub(crate) fn range_inclusive<'a>(&'a self, start: &[u8], end: &'a [u8]) -> RangeIter<'a> {
        if self.height == 0 || start > end {
            return RangeIter {
                inner: Iter { tree: self, leaf: NONE, pos: 0 },
                end,
            };
        }
        RangeIter {
            inner: self.range_from(start),
            end,
        }
    }

    /// Split this tree in half at a leaf boundary, returning `(pivot_key, right_tree, right_bytes)`.
    pub(crate) fn split_half(&mut self) -> (SmallBytes, Self, usize) {
        debug_assert!(self.len >= 2);
        let target = self.len / 2;
        let mut seen = 0usize;
        let mut cur = self.head_leaf;
        let mut left_tail = NONE;
        while cur != NONE {
            let l = self.leaves[cur as usize].len as usize;
            if seen + l > target && seen > 0 {
                break;
            }
            seen += l;
            left_tail = cur;
            cur = self.leaves[cur as usize].next;
        }
        let mut right_leaves: Vec<LeafNode> = Vec::new();
        let mut right_len = 0usize;
        let mut right_bytes = 0usize;
        let mut rcur = cur;
        while rcur != NONE {
            let next = self.leaves[rcur as usize].next;
            let mut moved = std::mem::replace(&mut self.leaves[rcur as usize], LeafNode::new());
            let mlen = moved.len as usize;
            right_len += mlen;
            for i in 0..mlen {
                right_bytes += moved.key(i).len() + moved.val(i).bytes.len();
            }
            let new_idx = right_leaves.len() as u32;
            moved.prev = if new_idx == 0 { NONE } else { new_idx - 1 };
            moved.next = NONE;
            if new_idx > 0 {
                right_leaves[(new_idx - 1) as usize].next = new_idx;
            }
            right_leaves.push(moved);
            self.free_leaves.push(rcur);
            rcur = next;
        }
        let pivot = right_leaves[0].key(0).clone();
        if left_tail != NONE {
            self.leaves[left_tail as usize].next = NONE;
        }
        // Compact left leaves into a tightly-sized Vec so split-off partitions
        // do not retain ~50% dead `free_leaves` capacity forever.
        let mut left_leaves: Vec<LeafNode> = Vec::with_capacity(seen.div_ceil(LEAF_CAP).max(1));
        let mut lcur = self.head_leaf;
        while lcur != NONE {
            let next = self.leaves[lcur as usize].next;
            let mut moved = std::mem::replace(&mut self.leaves[lcur as usize], LeafNode::new());
            let new_idx = left_leaves.len() as u32;
            moved.prev = if new_idx == 0 { NONE } else { new_idx - 1 };
            moved.next = NONE;
            if new_idx > 0 {
                left_leaves[(new_idx - 1) as usize].next = new_idx;
            }
            left_leaves.push(moved);
            lcur = next;
        }
        left_leaves.shrink_to_fit();
        self.head_leaf = if left_leaves.is_empty() { NONE } else { 0 };
        self.tail_leaf = if left_leaves.is_empty() {
            NONE
        } else {
            (left_leaves.len() - 1) as u32
        };
        self.leaves = left_leaves;
        self.free_leaves.clear();
        self.free_leaves.shrink_to_fit();
        self.len = seen;
        self.rebuild_internals_from_leaves();
        self.internals.shrink_to_fit();

        let mut right = Self {
            head_leaf: 0,
            tail_leaf: (right_leaves.len() - 1) as u32,
            leaves: right_leaves,
            internals: Vec::new(),
            free_leaves: Vec::new(),
            free_internals: Vec::new(),
            root: NONE,
            len: right_len,
            height: 0,
        };
        right.rebuild_internals_from_leaves();
        (pivot, right, right_bytes)
    }

    /// Rebuild internal levels bottom-up from the current doubly-linked leaf chain.
    fn rebuild_internals_from_leaves(&mut self) {
        self.internals.clear();
        self.free_internals.clear();
        if self.head_leaf == NONE {
            self.root = NONE;
            self.height = 0;
            return;
        }
        let mut level_nodes: Vec<(SmallBytes, u32)> = Vec::new();
        let mut cur = self.head_leaf;
        while cur != NONE {
            let leaf = &self.leaves[cur as usize];
            debug_assert!(leaf.len > 0);
            level_nodes.push((leaf.key(0).clone(), cur));
            cur = leaf.next;
        }
        if level_nodes.len() == 1 {
            self.root = level_nodes[0].1;
            self.height = 1;
            return;
        }
        let mut height = 1u8;
        let max_children = INTERNAL_CAP + 1;
        while level_nodes.len() > 1 {
            height += 1;
            let mut next_level: Vec<(SmallBytes, u32)> = Vec::new();
            let total = level_nodes.len();
            let mut i = 0usize;
            while i < total {
                let rem = total - i;
                let take = if rem <= max_children {
                    rem
                } else if rem < max_children + 2 {
                    rem / 2
                } else {
                    max_children
                };
                let int_idx = self.internals.len() as u32;
                let mut node = InternalNode::new();
                let first_k = level_nodes[i].0.clone();
                node.children[0] = level_nodes[i].1;
                for j in 1..take {
                    node.keys[j - 1].write(level_nodes[i + j].0.clone());
                    node.children[j] = level_nodes[i + j].1;
                }
                node.len = (take - 1) as u16;
                node.recompute_all_prefixes();
                self.internals.push(node);
                next_level.push((first_k, int_idx));
                i += take;
            }
            level_nodes = next_level;
        }
        self.root = level_nodes[0].1;
        self.height = height;
    }

    /// Remove all entries with `start <= key <= end`, returning `(removed_entries, removed_bytes)`.
    pub(crate) fn remove_range(&mut self, start: &[u8], end: &[u8]) -> (Vec<(SmallBytes, Row)>, usize) {
        if self.height == 0 || start > end {
            return (Vec::new(), 0);
        }
        let mut cur = self.find_leaf(start);
        let mut removed = Vec::new();
        let mut removed_bytes = 0usize;
        let mut any_leaf_emptied = false;
        while cur != NONE {
            let next = self.leaves[cur as usize].next;
            let leaf = &mut self.leaves[cur as usize];
            let len = leaf.len as usize;
            let lo = match leaf.search(start) {
                Ok(i) | Err(i) => i,
            };
            if lo >= len {
                cur = next;
                continue;
            }
            let mut hi = lo;
            let mut hit_end = false;
            while hi < len {
                if leaf.key_gt(hi, end) {
                    hit_end = true;
                    break;
                }
                hi += 1;
            }
            let count = hi - lo;
            if count > 0 {
                // SAFETY: slots `lo..hi` are moved out into `removed`, then `hi..len` are shifted
                // down by `count`, and `leaf.len` is reduced by `count`.
                unsafe {
                    for i in lo..hi {
                        let k = leaf.keys[i].assume_init_read();
                        let v = leaf.vals[i].assume_init_read();
                        removed_bytes += k.len() + v.bytes.len();
                        removed.push((k, v));
                    }
                    let tail = len - hi;
                    if tail > 0 {
                        ptr::copy(
                            leaf.prefixes.as_ptr().add(hi),
                            leaf.prefixes.as_mut_ptr().add(lo),
                            tail,
                        );
                        ptr::copy(
                            leaf.keys.as_ptr().add(hi),
                            leaf.keys.as_mut_ptr().add(lo),
                            tail,
                        );
                        ptr::copy(
                            leaf.vals.as_ptr().add(hi),
                            leaf.vals.as_mut_ptr().add(lo),
                            tail,
                        );
                    }
                }
                leaf.len = (len - count) as u16;
                self.len -= count;
                if leaf.len == 0 {
                    leaf.lcp_len = 0;
                    let prev = leaf.prev;
                    let nxt = leaf.next;
                    leaf.prev = NONE;
                    leaf.next = NONE;
                    if prev != NONE {
                        self.leaves[prev as usize].next = nxt;
                    } else {
                        self.head_leaf = nxt;
                    }
                    if nxt != NONE {
                        self.leaves[nxt as usize].prev = prev;
                    } else {
                        self.tail_leaf = prev;
                    }
                    self.free_leaves.push(cur);
                    any_leaf_emptied = true;
                } else if lo == 0 || hi == len || leaf.len <= 1 {
                    leaf.recompute_all_prefixes();
                }
            }
            if hit_end {
                break;
            }
            cur = next;
        }
        if any_leaf_emptied {
            self.rebuild_internals_from_leaves();
        }
        (removed, removed_bytes)
    }
}

pub(crate) struct Iter<'a> {
    tree: &'a BPlusTree,
    leaf: u32,
    pos: usize,
}

impl<'a> Iterator for Iter<'a> {
    type Item = (&'a SmallBytes, &'a Row);

    #[inline(always)]
    fn next(&mut self) -> Option<Self::Item> {
        if self.leaf == NONE {
            return None;
        }
        let leaf = &self.tree.leaves[self.leaf as usize];
        let item = (leaf.key(self.pos), leaf.val(self.pos));
        self.pos += 1;
        if self.pos >= leaf.len as usize {
            self.leaf = leaf.next;
            self.pos = 0;
        }
        Some(item)
    }
}

pub(crate) struct RevIter<'a> {
    tree: &'a BPlusTree,
    leaf: u32,
    pos: usize,
}

impl<'a> Iterator for RevIter<'a> {
    type Item = (&'a SmallBytes, &'a Row);

    #[inline(always)]
    fn next(&mut self) -> Option<Self::Item> {
        if self.leaf == NONE {
            return None;
        }
        let leaf = &self.tree.leaves[self.leaf as usize];
        let item = (leaf.key(self.pos), leaf.val(self.pos));
        if self.pos > 0 {
            self.pos -= 1;
        } else {
            let prev = leaf.prev;
            self.leaf = prev;
            if prev != NONE {
                self.pos = self.tree.leaves[prev as usize].len as usize - 1;
            }
        }
        Some(item)
    }
}

pub(crate) struct RangeIter<'a> {
    inner: Iter<'a>,
    end: &'a [u8],
}

impl<'a> Iterator for RangeIter<'a> {
    type Item = (&'a SmallBytes, &'a Row);

    #[inline(always)]
    fn next(&mut self) -> Option<Self::Item> {
        if self.inner.leaf == NONE {
            return None;
        }
        let leaf = &self.inner.tree.leaves[self.inner.leaf as usize];
        if leaf.key_gt(self.inner.pos, self.end) {
            self.inner.leaf = NONE;
            return None;
        }
        self.inner.next()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[test]
    fn differential_against_btreemap() {
        let mut tree = BPlusTree::new();
        let mut ref_map: BTreeMap<Vec<u8>, u64> = BTreeMap::new();
        let mut rng: u64 = 0x9e3779b97f4a7c15;
        let mut next_u64 = || {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            rng
        };

        for step in 0..8_000u64 {
            let kind = next_u64() % 10;
            let key: Vec<u8> = match next_u64() % 5 {
                0 => (next_u64() % 600).to_be_bytes().to_vec(),
                1 => {
                    let len = (next_u64() % 7) as usize;
                    let mut v = vec![0u8; len];
                    for b in &mut v {
                        *b = (next_u64() % 4) as u8;
                    }
                    v
                }
                2 => format!("prefix:{:04}:tail:{:02}", next_u64() % 200, next_u64() % 5).into_bytes(),
                3 => {
                    let mut v = b"same8byt".to_vec();
                    v.push((next_u64() % 64) as u8);
                    v
                }
                _ => (next_u64() % 1200).to_be_bytes().to_vec(),
            };
            if kind < 6 {
                let ver = step + 1;
                let row = Row {
                    version: ver,
                    bytes: SmallBytes::from_slice(&ver.to_be_bytes()),
                };
                match tree.entry(&key) {
                    Entry::Occupied(mut occ) => *occ.get_mut() = row,
                    Entry::Vacant(vac) => vac.insert(SmallBytes::from_slice(&key), row),
                }
                ref_map.insert(key, ver);
            } else if kind < 9 {
                let got = tree.remove_entry(&key).map(|(_, r)| r.version);
                let exp = ref_map.remove(&key);
                assert_eq!(got, exp);
            } else {
                let got = tree.get(&key).map(|r| r.version);
                let exp = ref_map.get(&key).copied();
                assert_eq!(got, exp);
            }
            assert_eq!(tree.len(), ref_map.len());
        }

        let got_all: Vec<(Vec<u8>, u64)> = tree
            .iter()
            .map(|(k, r)| (k.as_slice().to_vec(), r.version))
            .collect();
        let exp_all: Vec<(Vec<u8>, u64)> = ref_map.iter().map(|(k, &v)| (k.clone(), v)).collect();
        assert_eq!(got_all, exp_all);

        assert_eq!(
            tree.first_key_value().map(|(k, r)| (k.as_slice().to_vec(), r.version)),
            ref_map.first_key_value().map(|(k, &v)| (k.clone(), v))
        );
        assert_eq!(
            tree.last_key_value().map(|(k, r)| (k.as_slice().to_vec(), r.version)),
            ref_map.last_key_value().map(|(k, &v)| (k.clone(), v))
        );

        for (k, _) in &exp_all {
            let next_got = tree.range_after(k).next().map(|(k, r)| (k.as_slice().to_vec(), r.version));
            let next_exp = ref_map
                .range::<[u8], _>((std::ops::Bound::Excluded(k.as_slice()), std::ops::Bound::Unbounded))
                .next()
                .map(|(k, &v)| (k.clone(), v));
            assert_eq!(next_got, next_exp);

            let prev_got = tree.range_before_rev(k).next().map(|(k, r)| (k.as_slice().to_vec(), r.version));
            let prev_exp = ref_map
                .range::<[u8], _>((std::ops::Bound::Unbounded, std::ops::Bound::Excluded(k.as_slice())))
                .next_back()
                .map(|(k, &v)| (k.clone(), v));
            assert_eq!(prev_got, prev_exp);
        }

        let (pivot, right, _rbytes) = tree.split_half();
        assert!(!tree.is_empty() && !right.is_empty());
        assert_eq!(tree.len() + right.len(), exp_all.len());
        assert_eq!(right.first_key_value().unwrap().0.as_slice(), pivot.as_slice());
        let mut combined: Vec<(Vec<u8>, u64)> = tree
            .iter()
            .chain(right.iter())
            .map(|(k, r)| (k.as_slice().to_vec(), r.version))
            .collect();
        assert_eq!(combined, exp_all);

        for (k, _) in combined.drain(..) {
            let _ = tree.remove_entry(&k);
        }
        assert!(tree.is_empty());
        assert!(tree.first_key_value().is_none());
        assert!(tree.last_key_value().is_none());
    }

    #[test]
    fn sequential_insert_right_edge_fill_and_split_half_compaction() {
        let mut tree = BPlusTree::new();
        let n = 1024u32;
        for i in 0..n {
            let key = i.to_be_bytes().to_vec();
            let row = Row {
                version: i as u64,
                bytes: SmallBytes::from_slice(&key),
            };
            match tree.entry(&key) {
                Entry::Occupied(mut occ) => *occ.get_mut() = row,
                Entry::Vacant(vac) => vac.insert(SmallBytes::from_slice(&key), row),
            }
        }
        assert_eq!(tree.len(), n as usize);
        // Right-edge sequential split keeps leaves near 100% full instead of 50%.
        let min_leaves = (n as usize).div_ceil(LEAF_CAP);
        assert!(
            tree.leaves.len() <= min_leaves + 2,
            "expected near-full sequential leaves (<= {}), got {}",
            min_leaves + 2,
            tree.leaves.len()
        );

        let (pivot, right, _rbytes) = tree.split_half();
        assert!(tree.free_leaves.is_empty(), "left free_leaves should be compacted");
        assert!(
            tree.leaves.capacity() <= tree.leaves.len() + 2,
            "left leaves capacity should shrink after split_half: len={} cap={}",
            tree.leaves.len(),
            tree.leaves.capacity()
        );
        assert_eq!(tree.len() + right.len(), n as usize);
        assert_eq!(right.first_key_value().unwrap().0.as_slice(), pivot.as_slice());

        let got: Vec<u64> = tree
            .iter()
            .chain(right.iter())
            .map(|(_k, r)| r.version)
            .collect();
        let exp: Vec<u64> = (0..n as u64).collect();
        assert_eq!(got, exp);
    }

    #[test]
    fn bplus_tree_random_differential_matches_btreemap() {
        use std::collections::BTreeMap;
        let mut tree = BPlusTree::new();
        let mut oracle: BTreeMap<Vec<u8>, u64> = BTreeMap::new();
        let mut state: u64 = 0x5eed_cafe_1234_5678;
        let mut next_u64 = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };

        for step in 0..4000u64 {
            let op = next_u64() % 100;
            // Mix short (1-8 byte inline) and longer (16-24 byte heap) keys.
            let k_id = next_u64() % 320;
            let key: Vec<u8> = if k_id % 3 == 0 {
                format!("long-key-prefix-{k_id:06}").into_bytes()
            } else {
                (k_id as u32).to_be_bytes().to_vec()
            };

            if op < 55 {
                let row = Row {
                    version: step,
                    bytes: SmallBytes::from_slice(&step.to_le_bytes()),
                };
                match tree.entry(&key) {
                    Entry::Occupied(mut occ) => *occ.get_mut() = row,
                    Entry::Vacant(vac) => vac.insert(SmallBytes::from_slice(&key), row),
                }
                oracle.insert(key, step);
            } else if op < 85 {
                let got = tree.remove_entry(&key).map(|(_, r)| r.version);
                let exp = oracle.remove(&key);
                assert_eq!(got, exp, "remove mismatch at step {step}");
            } else if op < 95 {
                let got = tree.get(&key).map(|r| r.version);
                let exp = oracle.get(&key).copied();
                assert_eq!(got, exp, "get mismatch at step {step}");
            } else {
                // Range remove on a random sub-interval
                let a = (next_u64() % 320) as u32;
                let b = a + (next_u64() % 25) as u32;
                let lo = a.to_be_bytes().to_vec();
                let hi = b.to_be_bytes().to_vec();
                let (removed, _) = tree.remove_range(&lo, &hi);
                let exp_keys: Vec<Vec<u8>> = oracle
                    .range(lo.clone()..=hi.clone())
                    .map(|(k, _)| k.clone())
                    .collect();
                let mut exp_removed = Vec::with_capacity(exp_keys.len());
                for ek in exp_keys {
                    let v = oracle.remove(&ek).unwrap();
                    exp_removed.push((ek, v));
                }
                let got_removed: Vec<(Vec<u8>, u64)> = removed
                    .into_iter()
                    .map(|(k, r)| (k.as_slice().to_vec(), r.version))
                    .collect();
                assert_eq!(got_removed, exp_removed, "remove_range mismatch at step {step}");
            }

            assert_eq!(tree.len(), oracle.len(), "len mismatch at step {step}");
            if step % 250 == 0 {
                let got_all: Vec<(Vec<u8>, u64)> = tree
                    .iter()
                    .map(|(k, r)| (k.as_slice().to_vec(), r.version))
                    .collect();
                let exp_all: Vec<(Vec<u8>, u64)> =
                    oracle.iter().map(|(k, &v)| (k.clone(), v)).collect();
                assert_eq!(got_all, exp_all, "full iter mismatch at step {step}");
                assert_eq!(
                    tree.first_key_value().map(|(k, r)| (k.as_slice().to_vec(), r.version)),
                    oracle.first_key_value().map(|(k, &v)| (k.clone(), v)),
                );
                assert_eq!(
                    tree.last_key_value().map(|(k, r)| (k.as_slice().to_vec(), r.version)),
                    oracle.last_key_value().map(|(k, &v)| (k.clone(), v)),
                );
            }
        }
    }

    #[test]
    fn bplus_tree_underflow_leaf_merge_reclaims_leaves_and_matches_btreemap() {
        use std::collections::BTreeMap;
        let mut tree = BPlusTree::new();
        let mut oracle = BTreeMap::<Vec<u8>, u64>::new();

        let upsert = |t: &mut BPlusTree, k: &[u8], v: u64| {
            let row = Row { bytes: SmallBytes::from_slice(&v.to_le_bytes()), version: v };
            match t.entry(k) {
                Entry::Occupied(o) => *o.row = row,
                Entry::Vacant(vac) => { vac.insert(SmallBytes::from_slice(k), row); }
            }
        };

        // Populate 2000 keys to create a multi-level tree with many leaves.
        for i in 0u64..2000 {
            let k = format!("k_{i:06}").into_bytes();
            upsert(&mut tree, &k, i);
            oracle.insert(k, i);
        }
        let peak_live_leaves = tree.leaves.len() - tree.free_leaves.len();
        assert!(peak_live_leaves > 100);

        // Delete 3 out of every 4 keys so almost every leaf drops to <= LEAF_CAP/4 and merges.
        for i in 0u64..2000 {
            if i % 4 != 0 {
                let k = format!("k_{i:06}").into_bytes();
                let removed = tree.remove_entry(&k).expect("key must exist");
                assert_eq!(removed.0.as_slice(), k.as_slice());
                oracle.remove(&k);
            }
        }
        let after_merge_live_leaves = tree.leaves.len() - tree.free_leaves.len();
        assert!(
            after_merge_live_leaves < peak_live_leaves / 2,
            "expected underflow merge to reclaim >50% of leaves: peak={peak_live_leaves}, after={after_merge_live_leaves}"
        );

        // Verify exact forward & reverse iteration and point lookups against BTreeMap oracle.
        assert_eq!(tree.len(), oracle.len());
        let fwd: Vec<(Vec<u8>, u64)> = tree.iter().map(|(k, r)| (k.as_slice().to_vec(), r.version)).collect();
        let exp: Vec<(Vec<u8>, u64)> = oracle.iter().map(|(k, &v)| (k.clone(), v)).collect();
        assert_eq!(fwd, exp);

        // Churn with 5000 pseudo-random insert/delete operations across the merged tree.
        let mut rng = 0x517c_c1b7_2722_0a95u64;
        for step in 0u64..5000 {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            let key_num = rng % 1200;
            let k = format!("k_{key_num:06}").into_bytes();
            if (rng >> 32) & 1 == 0 {
                upsert(&mut tree, &k, step);
                oracle.insert(k, step);
            } else {
                let t_rm = tree.remove_entry(&k).map(|(_, r)| r.version);
                let o_rm = oracle.remove(&k);
                assert_eq!(t_rm, o_rm);
            }
        }
        assert_eq!(tree.len(), oracle.len());
        let fwd2: Vec<(Vec<u8>, u64)> = tree.iter().map(|(k, r)| (k.as_slice().to_vec(), r.version)).collect();
        let exp2: Vec<(Vec<u8>, u64)> = oracle.iter().map(|(k, &v)| (k.clone(), v)).collect();
        assert_eq!(fwd2, exp2);
    }


    #[test]
    fn uct_shared_prefix_and_short_cross_prefix_routing_p0_7() {
        let mut tree = BPlusTree::new();
        let mut ref_map: BTreeMap<Vec<u8>, u64> = BTreeMap::new();
        // Insert 2,000 keys all sharing a 24-byte `UCT\x01tenant/account/item/` prefix
        for i in 0..2_000u64 {
            let k = format!("UCT\x01tenant/account/item/{:08}", i * 3).into_bytes();
            let row = Row { version: i + 1, bytes: SmallBytes::from_slice(&i.to_be_bytes()) };
            match tree.entry(&k) {
                Entry::Occupied(mut o) => *o.get_mut() = row,
                Entry::Vacant(v) => v.insert(SmallBytes::from_slice(&k), row),
            }
            ref_map.insert(k, i);
        }
        // Probe short keys (`""`, `"A"`, `"UCT"`, `"UCT\x01tenant"`), greater keys (`"ZZZ"`), and interleaved misses
        for probe in [
            &b""[..],
            &b"A"[..],
            &b"UCT"[..],
            &b"UCT\x01"[..],
            &b"UCT\x01tenant"[..],
            &b"UCT\x01tenant/account/item/00000001"[..],
            &b"UCT\x01tenant/account/item/99999999"[..],
            &b"UCT\x02"[..],
            &b"ZZZZZZZZZZZZZZZZZZZZZZZZZZZZ"[..],
        ] {
            assert_eq!(tree.contains_key(probe), ref_map.contains_key(probe));
            assert_eq!(tree.get(probe).is_some(), ref_map.contains_key(probe));
        }
        // Now inject cross-prefix keys at head and tail boundaries to trigger lcp_len shrinkage & prefix refresh
        for extra in [
            b"000_head".to_vec(),
            b"UCT\x00_before".to_vec(),
            b"UCT\x01tenant/other/01".to_vec(),
            b"zzz_tail".to_vec(),
        ] {
            let row = Row { version: 9999, bytes: SmallBytes::from_slice(&9999u64.to_be_bytes()) };
            if let Entry::Vacant(v) = tree.entry(&extra) {
                v.insert(SmallBytes::from_slice(&extra), row);
            }
            ref_map.insert(extra, 9999);
        }
        assert_eq!(tree.len(), ref_map.len());
        for (k, &v) in &ref_map {
            assert!(tree.contains_key(k));
            let got = tree.get(k).expect("key must exist after LCP boundary shift");
            assert_eq!(got.bytes.as_slice(), &v.to_be_bytes());
        }
        let range_got: Vec<Vec<u8>> = tree
            .range_inclusive(b"UCT\x01tenant/account/item/00000030", b"UCT\x01tenant/account/item/00000120")
            .map(|(k, _)| k.as_slice().to_vec())
            .collect();
        let range_exp: Vec<Vec<u8>> = ref_map
            .range(b"UCT\x01tenant/account/item/00000030".to_vec()..=b"UCT\x01tenant/account/item/00000120".to_vec())
            .map(|(k, _)| k.clone())
            .collect();
        assert_eq!(range_got, range_exp);
    }

}
