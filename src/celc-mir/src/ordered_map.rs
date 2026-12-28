//! Insertion-ordered map storage. The hash slots point into the entry array;
//! they are private runtime state and never appear in a value encoding.
//!
//! Entries are stored in a 16-way persistent radix tree (`EntryTree`) and the
//! hash/order index is held behind `Arc<Index>`. Unique owners mutate in place
//! without copying; updating an existing key on a shared (snapshot-retained)
//! map path-copies only O(log_16 N) tree nodes and shares the index untouched.
use crate::sum_layout::{map_key, Value};
use std::collections::hash_map::RandomState;
use std::hash::BuildHasher;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

pub const SMALL_MAP_LIMIT: usize = 8;
const EMPTY: u32 = 0;
const DELETED: u32 = u32::MAX;
const RADIX_BITS: u32 = 4;
const RADIX_SIZE: usize = 1 << RADIX_BITS;
const RADIX_MASK: usize = RADIX_SIZE - 1;
type HeapMask = u16;
const _: () = assert!(RADIX_SIZE <= HeapMask::BITS as usize);
type Entry = (Value, Value);

#[inline(always)]
fn value_is_trivial_copy(v: &Value) -> bool {
    const _: () = {
        fn assert_copy<T: Copy>() {}
        let _ = assert_copy::<(
            i64,
            u64,
            crate::sum_layout::WideValue,
            crate::sum_layout::FloatValue,
            bool,
            char,
            crate::sum_layout::AtomId,
        )>;
    };
    matches!(
        v,
        Value::I64(_)
            | Value::U64(_)
            | Value::Wide(_)
            | Value::Float(_)
            | Value::Bool(_)
            | Value::Char(_)
            | Value::Atom(_)
            | Value::None
            | Value::Variant { payload: None, .. }
    )
}

#[inline(always)]
fn entry_pair_has_heap(entry: &Entry) -> bool {
    !value_is_trivial_copy(&entry.0) || !value_is_trivial_copy(&entry.1)
}

#[inline(always)]
fn entry_opt_has_heap(entry: &Option<Entry>) -> bool {
    entry.as_ref().is_some_and(entry_pair_has_heap)
}

struct LeafNode {
    len: u8,
    heap_mask: HeapMask,
    items: std::mem::ManuallyDrop<[Option<Entry>; RADIX_SIZE]>,
}

impl Drop for LeafNode {
    #[inline]
    fn drop(&mut self) {
        let mut mask = self.heap_mask;
        if mask != 0 {
            while mask != 0 {
                let idx = mask.trailing_zeros() as usize;
                if idx < self.len as usize {
                    unsafe {
                        std::ptr::drop_in_place(&mut self.items[idx]);
                    }
                }
                mask &= mask - 1;
            }
        }
    }
}

impl Clone for LeafNode {
    #[inline]
    fn clone(&self) -> Self {
        // SAFETY: Bitwise copy preserves all pure-scalar `Copy` slots and unoccupied `None`
        // slots in one memcpy; every heap-bearing slot indicated by `self.heap_mask` is
        // immediately overwritten via `ptr::write` with a fresh `.clone()` without dropping
        // the un-cloned bitwise copy.
        unsafe {
            let mut out = std::ptr::read(self);
            let mut m = self.heap_mask;
            let len = self.len as usize;
            let items_ptr = out.items.as_mut_ptr();
            while m != 0 {
                let i = m.trailing_zeros() as usize;
                if i < len {
                    std::ptr::write(items_ptr.add(i), self.items[i].clone());
                }
                m &= m - 1;
            }
            out
        }
    }
}

impl LeafNode {
    #[inline]
    fn new() -> Self {
        Self {
            len: 0,
            heap_mask: 0,
            items: std::mem::ManuallyDrop::new(std::array::from_fn(|_| None)),
        }
    }

    #[inline]
    fn as_slice(&self) -> &[Option<Entry>] {
        &self.items[..self.len as usize]
    }

    #[inline]
    fn push(&mut self, value: Option<Entry>) {
        let idx = self.len as usize;
        debug_assert!(idx < RADIX_SIZE);
        if entry_opt_has_heap(&value) {
            self.heap_mask |= (1 as HeapMask) << idx;
        }
        self.items[idx] = value;
        self.len += 1;
    }

    #[inline(always)]
    fn set_slot_in_place(&mut self, slot_idx: usize, entry: Entry) -> Option<Entry> {
        let bit = (1 as HeapMask) << slot_idx;
        if entry_pair_has_heap(&entry) {
            self.heap_mask |= bit;
        } else {
            self.heap_mask &= !bit;
        }
        self.items[slot_idx].replace(entry)
    }

    #[inline(always)]
    fn set_slot_discard_in_place(&mut self, slot_idx: usize, entry: Entry) {
        let bit = (1 as HeapMask) << slot_idx;
        let new_has_heap = entry_pair_has_heap(&entry);
        if (self.heap_mask & bit) == 0 {
            // Old slot is guaranteed pure scalar or None (no drop needed).
            unsafe {
                std::ptr::write(&mut self.items[slot_idx], Some(entry));
            }
        } else {
            self.items[slot_idx] = Some(entry);
        }
        if new_has_heap {
            self.heap_mask |= bit;
        } else {
            self.heap_mask &= !bit;
        }
    }

    #[inline(always)]
    fn set_value_in_place(&mut self, slot_idx: usize, value: Value) -> Value {
        let slot = self.items[slot_idx].as_mut().unwrap();
        let bit = (1 as HeapMask) << slot_idx;
        let has_heap = !value_is_trivial_copy(&slot.0) || !value_is_trivial_copy(&value);
        if has_heap {
            self.heap_mask |= bit;
        } else {
            self.heap_mask &= !bit;
        }
        std::mem::replace(&mut slot.1, value)
    }

    #[inline(always)]
    fn set_value_discard_in_place(&mut self, slot_idx: usize, value: Value) {
        let bit = (1 as HeapMask) << slot_idx;
        let old_has_heap = (self.heap_mask & bit) != 0;
        let slot = self.items[slot_idx].as_mut().unwrap();
        let new_val_has_heap = !value_is_trivial_copy(&value);
        if !old_has_heap {
            unsafe {
                std::ptr::write(&mut slot.1, value);
            }
            if new_val_has_heap {
                self.heap_mask |= bit;
            }
        } else {
            let key_has_heap = !value_is_trivial_copy(&slot.0);
            slot.1 = value;
            if key_has_heap || new_val_has_heap {
                self.heap_mask |= bit;
            } else {
                self.heap_mask &= !bit;
            }
        }
    }

    #[inline(always)]
    fn clone_replacing_discard(&self, slot_idx: usize, entry: Entry) -> Arc<Self> {
        let bit = (1 as HeapMask) << slot_idx;
        let new_bit = if entry_pair_has_heap(&entry) { bit } else { 0 };
        let other_heap = self.heap_mask & !bit;
        let mut uninit = Arc::<Self>::new_uninit();
        let dst = Arc::get_mut(&mut uninit).unwrap().as_mut_ptr();
        unsafe {
            std::ptr::copy_nonoverlapping(self as *const Self, dst, 1);
            (*dst).heap_mask = other_heap | new_bit;
            let items_ptr = std::ptr::addr_of_mut!((*dst).items) as *mut Option<Entry>;
            std::ptr::write(items_ptr.add(slot_idx), Some(entry));
            let mut m = other_heap;
            let len = self.len as usize;
            while m != 0 {
                let i = m.trailing_zeros() as usize;
                if i < len {
                    std::ptr::write(items_ptr.add(i), self.items[i].clone());
                }
                m &= m - 1;
            }
            uninit.assume_init()
        }
    }

    #[inline(always)]
    fn clone_replacing_value_discard(&self, slot_idx: usize, value: Value) -> Arc<Self> {
        let key = self.items[slot_idx].as_ref().unwrap().0.clone();
        self.clone_replacing_discard(slot_idx, (key, value))
    }

    #[inline(always)]
    fn clone_replacing_value(&self, slot_idx: usize, value: Value) -> (Arc<Self>, Value) {
        let old_val = self.items[slot_idx].as_ref().unwrap().1.clone();
        (self.clone_replacing_value_discard(slot_idx, value), old_val)
    }

    #[inline(always)]
    fn clone_replacing(&self, slot_idx: usize, entry: Entry) -> (Arc<Self>, Option<Entry>) {
        let old = self.items[slot_idx].clone();
        (self.clone_replacing_discard(slot_idx, entry), old)
    }

    fn remove(&mut self, index: usize) -> Option<Entry> {
        let len = self.len as usize;
        debug_assert!(index < len);
        let removed = self.items[index].take();
        for i in index..len - 1 {
            self.items[i] = self.items[i + 1].take();
        }
        self.len -= 1;
        let low_mask = ((1 as HeapMask) << index) - 1;
        let high = self.heap_mask.checked_shr((index + 1) as u32).unwrap_or(0) << index;
        self.heap_mask = (self.heap_mask & low_mask) | high;
        removed
    }
}

struct BranchNode {
    len: u8,
    children: std::mem::ManuallyDrop<[Option<EntryNode>; RADIX_SIZE]>,
}

impl Drop for BranchNode {
    #[inline]
    fn drop(&mut self) {
        for i in 0..self.len as usize {
            unsafe {
                std::ptr::drop_in_place(&mut self.children[i]);
            }
        }
    }
}

impl Clone for BranchNode {
    #[inline]
    fn clone(&self) -> Self {
        let len = self.len as usize;
        let mut children: [Option<EntryNode>; RADIX_SIZE] = std::array::from_fn(|_| None);
        for i in 0..len {
            children[i] = self.children[i].clone();
        }
        Self {
            len: self.len,
            children: std::mem::ManuallyDrop::new(children),
        }
    }
}

impl BranchNode {
    #[inline]
    fn new() -> Self {
        Self {
            len: 0,
            children: std::mem::ManuallyDrop::new(std::array::from_fn(|_| None)),
        }
    }

    #[inline]
    fn as_slice(&self) -> &[Option<EntryNode>] {
        &self.children[..self.len as usize]
    }

    #[inline]
    fn push(&mut self, child: EntryNode) {
        let idx = self.len as usize;
        debug_assert!(idx < RADIX_SIZE);
        self.children[idx] = Some(child);
        self.len += 1;
    }

    #[inline(always)]
    fn clone_replacing(&self, sub: usize, new_child: EntryNode) -> Arc<Self> {
        let len = self.len as usize;
        debug_assert!(sub < len);
        let mut uninit = Arc::<Self>::new_uninit();
        let dst = Arc::get_mut(&mut uninit).unwrap().as_mut_ptr();
        unsafe {
            std::ptr::addr_of_mut!((*dst).len).write(self.len);
            let children_ptr = std::ptr::addr_of_mut!((*dst).children) as *mut Option<EntryNode>;
            let mut new_slot = Some(new_child);
            for i in 0..len {
                if i == sub {
                    children_ptr.add(i).write(new_slot.take());
                } else {
                    children_ptr.add(i).write(self.children[i].clone());
                }
            }
            for i in len..RADIX_SIZE {
                children_ptr.add(i).write(None);
            }
            uninit.assume_init()
        }
    }
}

#[derive(Clone)]
enum EntryNode {
    Leaf(Arc<LeafNode>),
    Branch(Arc<BranchNode>),
}

impl EntryNode {
    fn storage_bytes(&self) -> usize {
        match self {
            EntryNode::Leaf(_) => std::mem::size_of::<LeafNode>(),
            EntryNode::Branch(branch) => {
                std::mem::size_of::<BranchNode>()
                    + branch
                        .as_slice()
                        .iter()
                        .flatten()
                        .map(|c| c.storage_bytes())
                        .sum::<usize>()
            }
        }
    }

    fn push_at(&mut self, index: usize, shift: u32, value: Option<Entry>) {
        match self {
            EntryNode::Leaf(leaf) => {
                debug_assert_eq!(shift, 0);
                let leaf = Arc::make_mut(leaf);
                debug_assert_eq!(leaf.len as usize, index & RADIX_MASK);
                leaf.push(value);
            }
            EntryNode::Branch(branch) => {
                let branch = Arc::make_mut(branch);
                let sub = (index >> shift) & RADIX_MASK;
                let next_shift = shift - RADIX_BITS;
                if sub == branch.len as usize {
                    let mut child = if next_shift == 0 {
                        EntryNode::Leaf(Arc::new(LeafNode::new()))
                    } else {
                        EntryNode::Branch(Arc::new(BranchNode::new()))
                    };
                    child.push_at(index, next_shift, value);
                    branch.push(child);
                } else {
                    branch.children[sub]
                        .as_mut()
                        .unwrap()
                        .push_at(index, next_shift, value);
                }
            }
        }
    }

    fn collect_values_mut<'a>(&'a mut self, out: &mut Vec<&'a mut Value>) {
        match self {
            EntryNode::Leaf(leaf) => {
                let leaf = Arc::make_mut(leaf);
                let len = leaf.len as usize;
                // Callers may mutate returned `&mut Value` into heap-bearing variants.
                leaf.heap_mask = if len >= HeapMask::BITS as usize {
                    HeapMask::MAX
                } else {
                    ((1 as HeapMask) << len) - 1
                };
                for entry in &mut leaf.items[..len] {
                    if let Some((_, value)) = entry.as_mut() {
                        out.push(value);
                    }
                }
            }
            EntryNode::Branch(branch) => {
                let branch = Arc::make_mut(branch);
                let len = branch.len as usize;
                for child in &mut branch.children[..len] {
                    if let Some(child) = child.as_mut() {
                        child.collect_values_mut(out);
                    }
                }
            }
        }
    }

    fn collect_some(&self, out: &mut Vec<Entry>) {
        match self {
            EntryNode::Leaf(leaf) => {
                for pair in leaf.as_slice().iter().flatten() {
                    out.push(pair.clone());
                }
            }
            EntryNode::Branch(branch) => {
                for child in branch.as_slice().iter().flatten() {
                    child.collect_some(out);
                }
            }
        }
    }

    #[inline]
    fn replaced_discard(&self, index: usize, shift: u32, entry: Entry) -> Option<EntryNode> {
        match self {
            EntryNode::Leaf(leaf) => {
                let slot_idx = index & RADIX_MASK;
                Some(EntryNode::Leaf(leaf.clone_replacing_discard(slot_idx, entry)))
            }
            EntryNode::Branch(branch) => {
                let sub = (index >> shift) & RADIX_MASK;
                let child = branch.children[sub].as_ref()?;
                let new_child = child.replaced_discard(index, shift - RADIX_BITS, entry)?;
                Some(EntryNode::Branch(branch.clone_replacing(sub, new_child)))
            }
        }
    }

    #[inline]
    fn set_cow_discard_at(&mut self, index: usize, shift: u32, entry: Entry) {
        match self {
            EntryNode::Leaf(leaf) => {
                let slot_idx = index & RADIX_MASK;
                if let Some(leaf_mut) = Arc::get_mut(leaf) {
                    leaf_mut.set_slot_discard_in_place(slot_idx, entry);
                } else {
                    *leaf = leaf.clone_replacing_discard(slot_idx, entry);
                }
            }
            EntryNode::Branch(branch) => {
                let sub = (index >> shift) & RADIX_MASK;
                if let Some(branch_mut) = Arc::get_mut(branch) {
                    if let Some(child) = branch_mut.children[sub].as_mut() {
                        child.set_cow_discard_at(index, shift - RADIX_BITS, entry);
                    }
                } else if let Some(child) = branch.children[sub].as_ref() {
                    if let Some(new_child) = child.replaced_discard(index, shift - RADIX_BITS, entry) {
                        *branch = branch.clone_replacing(sub, new_child);
                    }
                }
            }
        }
    }

    #[inline]
    fn replaced_returning_old(
        &self,
        index: usize,
        shift: u32,
        entry: Entry,
    ) -> Option<(EntryNode, Option<Entry>)> {
        match self {
            EntryNode::Leaf(leaf) => {
                let slot_idx = index & RADIX_MASK;
                let (new_leaf, old) = leaf.clone_replacing(slot_idx, entry);
                Some((EntryNode::Leaf(new_leaf), old))
            }
            EntryNode::Branch(branch) => {
                let sub = (index >> shift) & RADIX_MASK;
                let child = branch.children[sub].as_ref()?;
                let (new_child, old) =
                    child.replaced_returning_old(index, shift - RADIX_BITS, entry)?;
                Some((EntryNode::Branch(branch.clone_replacing(sub, new_child)), old))
            }
        }
    }

    #[inline]
    fn set_cow_at(&mut self, index: usize, shift: u32, entry: Entry) -> Option<Entry> {
        match self {
            EntryNode::Leaf(leaf) => {
                let slot_idx = index & RADIX_MASK;
                if let Some(leaf_mut) = Arc::get_mut(leaf) {
                    leaf_mut.set_slot_in_place(slot_idx, entry)
                } else {
                    let (new_leaf, old) = leaf.clone_replacing(slot_idx, entry);
                    *leaf = new_leaf;
                    old
                }
            }
            EntryNode::Branch(branch) => {
                let sub = (index >> shift) & RADIX_MASK;
                if let Some(branch_mut) = Arc::get_mut(branch) {
                    branch_mut.children[sub]
                        .as_mut()?
                        .set_cow_at(index, shift - RADIX_BITS, entry)
                } else {
                    let child = branch.children[sub].as_ref()?;
                    let (new_child, old) =
                        child.replaced_returning_old(index, shift - RADIX_BITS, entry)?;
                    *branch = branch.clone_replacing(sub, new_child);
                    old
                }
            }
        }
    }
}

#[derive(Clone)]
struct EntryTree {
    root: EntryNode,
    len: usize,
    shift: u32,
}

impl Default for EntryTree {
    fn default() -> Self {
        Self {
            root: EntryNode::Leaf(Arc::new(LeafNode::new())),
            len: 0,
            shift: 0,
        }
    }
}

impl EntryTree {
    #[inline]
    fn len(&self) -> usize {
        self.len
    }

    #[inline]
    fn is_empty(&self) -> bool {
        self.len == 0
    }

    #[inline]
    fn get(&self, index: usize) -> Option<&Option<Entry>> {
        if index >= self.len {
            return None;
        }
        let mut node: &EntryNode = &self.root;
        let mut shift = self.shift;
        loop {
            match node {
                EntryNode::Leaf(leaf) => {
                    // SAFETY: `index < self.len` guarantees `index & RADIX_MASK < leaf.len <= RADIX_SIZE`.
                    return Some(&leaf.items[index & RADIX_MASK]);
                }
                EntryNode::Branch(branch) => {
                    let sub = (index >> shift) & RADIX_MASK;
                    node = branch.children[sub].as_ref()?;
                    shift -= RADIX_BITS;
                }
            }
        }
    }

    #[inline]
    fn set_cow(&mut self, index: usize, entry: Entry) -> Option<Entry> {
        if index >= self.len {
            return None;
        }
        self.root.set_cow_at(index, self.shift, entry)
    }

    #[inline]
    fn set_cow_discard(&mut self, index: usize, entry: Entry) {
        if index >= self.len {
            return;
        }
        self.root.set_cow_discard_at(index, self.shift, entry);
    }

    #[inline]
    fn set_value_in_place(&mut self, index: usize, value: Value) -> Value {
        debug_assert!(index < self.len);
        fn go(node: &mut EntryNode, index: usize, shift: u32, value: Value) -> Value {
            match node {
                EntryNode::Leaf(leaf) => {
                    let slot_idx = index & RADIX_MASK;
                    if let Some(leaf_mut) = Arc::get_mut(leaf) {
                        leaf_mut.set_value_in_place(slot_idx, value)
                    } else {
                        let (new_leaf, old_val) = leaf.clone_replacing_value(slot_idx, value);
                        *leaf = new_leaf;
                        old_val
                    }
                }
                EntryNode::Branch(branch) => {
                    let sub = (index >> shift) & RADIX_MASK;
                    if let Some(branch_mut) = Arc::get_mut(branch) {
                        go(branch_mut.children[sub].as_mut().unwrap(), index, shift - RADIX_BITS, value)
                    } else {
                        let mut child = branch.children[sub].as_ref().unwrap().clone();
                        let old_val = go(&mut child, index, shift - RADIX_BITS, value);
                        *branch = branch.clone_replacing(sub, child);
                        old_val
                    }
                }
            }
        }
        go(&mut self.root, index, self.shift, value)
    }

    #[inline]
    fn set_value_discard_in_place(&mut self, index: usize, value: Value) {
        debug_assert!(index < self.len);
        fn go(node: &mut EntryNode, index: usize, shift: u32, value: Value) {
            match node {
                EntryNode::Leaf(leaf) => {
                    let slot_idx = index & RADIX_MASK;
                    if let Some(leaf_mut) = Arc::get_mut(leaf) {
                        leaf_mut.set_value_discard_in_place(slot_idx, value);
                    } else {
                        *leaf = leaf.clone_replacing_value_discard(slot_idx, value);
                    }
                }
                EntryNode::Branch(branch) => {
                    let sub = (index >> shift) & RADIX_MASK;
                    if let Some(branch_mut) = Arc::get_mut(branch) {
                        go(branch_mut.children[sub].as_mut().unwrap(), index, shift - RADIX_BITS, value);
                    } else {
                        let mut child = branch.children[sub].as_ref().unwrap().clone();
                        go(&mut child, index, shift - RADIX_BITS, value);
                        *branch = branch.clone_replacing(sub, child);
                    }
                }
            }
        }
        go(&mut self.root, index, self.shift, value);
    }

    #[inline]
    fn get_mut(&mut self, index: usize) -> Option<&mut Option<Entry>> {
        if index >= self.len {
            return None;
        }
        let mut node: &mut EntryNode = &mut self.root;
        let mut shift = self.shift;
        loop {
            match node {
                EntryNode::Leaf(leaf) => {
                    let leaf = Arc::make_mut(leaf);
                    let len = leaf.len as usize;
                    let slot_idx = index & RADIX_MASK;
                    if slot_idx < len {
                        // Conservative mark since caller receives `&mut Option<Entry>`.
                        leaf.heap_mask |= (1 as HeapMask) << slot_idx;
                        return Some(&mut leaf.items[slot_idx]);
                    }
                    return None;
                }
                EntryNode::Branch(branch) => {
                    let branch = Arc::make_mut(branch);
                    let sub = (index >> shift) & RADIX_MASK;
                    let len = branch.len as usize;
                    node = branch.children[..len].get_mut(sub)?.as_mut()?;
                    shift -= RADIX_BITS;
                }
            }
        }
    }

    fn push(&mut self, value: Option<Entry>) {
        let index = self.len;
        let capacity = RADIX_SIZE << self.shift;
        if index == capacity {
            let old_root = self.root.clone();
            let mut branch = BranchNode::new();
            branch.push(old_root);
            self.root = EntryNode::Branch(Arc::new(branch));
            self.shift += RADIX_BITS;
        }
        let shift = self.shift;
        self.root.push_at(index, shift, value);
        self.len += 1;
    }

    fn remove_small(&mut self, index: usize) -> Option<Entry> {
        debug_assert_eq!(self.shift, 0);
        let EntryNode::Leaf(leaf) = &mut self.root else {
            unreachable!("small map is always a single leaf");
        };
        let leaf = Arc::make_mut(leaf);
        let removed = leaf.remove(index);
        self.len = leaf.len as usize;
        removed
    }

    fn from_entries(entries: Vec<Entry>) -> Self {
        let len = entries.len();
        if len <= RADIX_SIZE {
            let mut leaf = LeafNode::new();
            for entry in entries {
                leaf.push(Some(entry));
            }
            return Self {
                root: EntryNode::Leaf(Arc::new(leaf)),
                len,
                shift: 0,
            };
        }
        let mut level: Vec<EntryNode> = Vec::with_capacity(len.div_ceil(RADIX_SIZE));
        let mut iter = entries.into_iter();
        loop {
            let mut leaf = LeafNode::new();
            for entry in iter.by_ref().take(RADIX_SIZE) {
                leaf.push(Some(entry));
            }
            if leaf.len == 0 {
                break;
            }
            level.push(EntryNode::Leaf(Arc::new(leaf)));
        }
        let mut shift = 0u32;
        while level.len() > 1 {
            shift += RADIX_BITS;
            let mut next = Vec::with_capacity(level.len().div_ceil(RADIX_SIZE));
            let mut liter = level.into_iter();
            loop {
                let mut branch = BranchNode::new();
                for child in liter.by_ref().take(RADIX_SIZE) {
                    branch.push(child);
                }
                if branch.len == 0 {
                    break;
                }
                next.push(EntryNode::Branch(Arc::new(branch)));
            }
            level = next;
        }
        Self {
            root: level.into_iter().next().unwrap(),
            len,
            shift,
        }
    }

    fn compact_from(&self) -> Vec<Entry> {
        let mut out = Vec::with_capacity(self.len);
        self.root.collect_some(&mut out);
        out
    }

    fn storage_bytes(&self) -> usize {
        self.root.storage_bytes()
    }

    fn will_allocate_on_push(&self) -> bool {
        if self.len == (RADIX_SIZE << self.shift) {
            return true;
        }
        if (self.len & RADIX_MASK) == 0 && self.len > 0 {
            return true;
        }
        false
    }
}

const SMALL_INLINE_CAP: usize = 4;

#[derive(Clone)]
struct SmallOrderedMap {
    len: u8,
    unique_keys: bool,
    items: [Option<Entry>; SMALL_INLINE_CAP],
}

impl SmallOrderedMap {
    #[inline]
    fn single(key: Value, value: Value) -> Self {
        Self {
            len: 1,
            unique_keys: true,
            items: [Some((key, value)), None, None, None],
        }
    }

    #[inline]
    fn from_vec(entries: Vec<Entry>, unique_keys: bool) -> Self {
        debug_assert!(entries.len() <= SMALL_INLINE_CAP);
        let mut items: [Option<Entry>; SMALL_INLINE_CAP] = [None, None, None, None];
        let len = entries.len() as u8;
        for (slot, entry) in items.iter_mut().zip(entries) {
            *slot = Some(entry);
        }
        Self {
            len,
            unique_keys,
            items,
        }
    }

    #[inline]
    fn as_slice(&self) -> &[Option<Entry>] {
        &self.items[..self.len as usize]
    }

    #[inline]
    fn probe(&self, key: &Value) -> (Option<usize>, usize, usize) {
        let items = self.as_slice();
        for (idx, item) in items.iter().enumerate() {
            if let Some((candidate, _)) = item.as_ref() {
                if candidate == key {
                    return (Some(idx), 0, idx + 1);
                }
            }
        }
        (None, 0, items.len())
    }

    #[inline]
    fn probe_text(&self, key: &str) -> Option<usize> {
        let items = self.as_slice();
        for (idx, item) in items.iter().enumerate() {
            if let Some((Value::Text(t), _)) = item.as_ref() {
                if t == key {
                    return Some(idx);
                }
            }
        }
        None
    }

    #[inline]
    fn push(&mut self, entry: Entry) {
        let idx = self.len as usize;
        debug_assert!(idx < SMALL_INLINE_CAP);
        self.items[idx] = Some(entry);
        self.len += 1;
    }

    fn remove(&mut self, index: usize) -> Option<Entry> {
        let len = self.len as usize;
        debug_assert!(index < len);
        let removed = self.items[index].take();
        for i in index..len - 1 {
            self.items[i] = self.items[i + 1].take();
        }
        self.len -= 1;
        removed
    }

    fn into_large_with(self, extra: Entry) -> OrderedMapInner {
        let mut leaf = LeafNode::new();
        for item in self.items.into_iter().take(self.len as usize) {
            leaf.push(item);
        }
        leaf.push(Some(extra));
        let len = leaf.len as usize;
        OrderedMapInner {
            entries: EntryTree {
                root: EntryNode::Leaf(Arc::new(leaf)),
                len,
                shift: 0,
            },
            index: None,
            unique_keys: self.unique_keys,
        }
    }

    fn to_large_with(&self, extra: Entry) -> OrderedMapInner {
        let mut leaf = LeafNode::new();
        for item in self.as_slice() {
            leaf.push(item.clone());
        }
        leaf.push(Some(extra));
        let len = leaf.len as usize;
        OrderedMapInner {
            entries: EntryTree {
                root: EntryNode::Leaf(Arc::new(leaf)),
                len,
                shift: 0,
            },
            index: None,
            unique_keys: self.unique_keys,
        }
    }
}

const DELTA_CAP: usize = 32;

#[derive(Clone)]
struct OrderedMapInner {
    entries: EntryTree,
    index: Option<Arc<Index>>,
    unique_keys: bool,
}

impl Default for OrderedMapInner {
    fn default() -> Self {
        Self {
            entries: EntryTree::default(),
            index: None,
            unique_keys: true,
        }
    }
}

impl OrderedMapInner {
    #[inline]
    fn entry_at(&self, position: usize) -> Option<&Entry> {
        self.entries.get(position)?.as_ref()
    }

    #[inline]
    fn len(&self) -> usize {
        self.index
            .as_ref()
            .map_or(self.entries.len(), |index| index.len)
    }

    #[inline]
    fn storage_bytes(&self) -> usize {
        self.entries.storage_bytes()
            + self.index.as_ref().map_or(0, |index| {
                std::mem::size_of::<Index>()
                    + (index.slots.capacity() + index.order.capacity())
                        * std::mem::size_of::<u32>()
            })
    }
}

/// Lightweight persistent overlay node chained on top of an immutable `OrderedMapInner`.
/// Supports BOTH existing-key overwrites (`pos < base.entries.len()`) and new-key inserts
/// (`pos >= base.entries.len()`) in O(1) (~96 bytes) with 64-bit bloom filters (`pos_mask`
/// and `key_mask`), avoiding O(N) full-table CoW clones on shared `Large` maps until `DELTA_CAP`.
struct DeltaNode {
    prev: Option<Arc<DeltaNode>>,
    pos_mask: u64,
    key_mask: u64,
    key_hash: u64,
    pos: u32,
    added: u8,
    depth: u8,
    entry: Entry,
}

impl DeltaNode {
    #[inline]
    fn root_insert(pos: u32, entry: Entry) -> Self {
        let h = hash_value_key(&entry.0);
        Self {
            prev: None,
            pos_mask: 1u64 << (pos & 63),
            key_mask: 1u64 << (h & 63),
            key_hash: h,
            pos,
            added: 1,
            depth: 1,
            entry,
        }
    }

    #[inline]
    fn find_delta(&self, pos: u32) -> Option<&Entry> {
        let bit = 1u64 << (pos & 63);
        if (self.pos_mask & bit) == 0 {
            return None;
        }
        let mut cur: Option<&DeltaNode> = Some(self);
        while let Some(d) = cur {
            if d.pos == pos {
                return Some(&d.entry);
            }
            cur = d.prev.as_deref();
            if let Some(next) = cur {
                if (next.pos_mask & bit) == 0 {
                    return None;
                }
            }
        }
        None
    }

    #[inline]
    fn find_added(&self, key: &Value, base_entries: u32) -> Option<(u32, &Entry)> {
        if self.added == 0 {
            return None;
        }
        let h = hash_value_key(key);
        let bit = 1u64 << (h & 63);
        if (self.key_mask & bit) == 0 {
            return None;
        }
        let mut cur: Option<&DeltaNode> = Some(self);
        while let Some(d) = cur {
            if d.pos >= base_entries && d.key_hash == h && d.entry.0 == *key {
                return Some((d.pos, &d.entry));
            }
            cur = d.prev.as_deref();
            if let Some(next) = cur {
                if (next.key_mask & bit) == 0 {
                    return None;
                }
            }
        }
        None
    }

    #[inline]
    fn find_added_text(&self, key: &str, base_entries: u32) -> Option<(u32, &Entry)> {
        if self.added == 0 {
            return None;
        }
        let h = hash_map_key(crate::sum_layout::MapKey::Text(key));
        let bit = 1u64 << (h & 63);
        if (self.key_mask & bit) == 0 {
            return None;
        }
        let mut cur: Option<&DeltaNode> = Some(self);
        while let Some(d) = cur {
            if d.pos >= base_entries
                && d.key_hash == h
                && matches!(&d.entry.0, Value::Text(t) if t == key)
            {
                return Some((d.pos, &d.entry));
            }
            cur = d.prev.as_deref();
            if let Some(next) = cur {
                if (next.key_mask & bit) == 0 {
                    return None;
                }
            }
        }
        None
    }

    #[inline]
    fn entry_at<'a>(&'a self, base: &'a OrderedMapInner, position: usize) -> Option<&'a Entry> {
        if let Some(entry) = self.find_delta(position as u32) {
            return Some(entry);
        }
        base.entry_at(position)
    }

    fn materialize(&self, base: &OrderedMapInner) -> OrderedMapInner {
        let mut chain: [Option<&DeltaNode>; DELTA_CAP] = [None; DELTA_CAP];
        let mut count = 0usize;
        let mut cur: Option<&DeltaNode> = Some(self);
        while let Some(d) = cur {
            debug_assert!(count < DELTA_CAP);
            chain[count] = Some(d);
            count += 1;
            cur = d.prev.as_deref();
        }
        let base_entries = base.entries.len() as u32;
        let mut inner = base.clone();
        for d in chain[..count].iter().rev() {
            let d = d.unwrap();
            if d.pos < base_entries {
                *inner.entries.get_mut(d.pos as usize).unwrap() = Some(d.entry.clone());
            } else {
                let (position, slot, _) = inner.probe(&d.entry.0);
                inner.put_probed(d.entry.0.clone(), d.entry.1.clone(), position, slot);
            }
        }
        inner
    }


}

#[inline]
fn hash_value_key(key: &Value) -> u64 {
    map_key(key).map(hash_map_key).unwrap_or(0)
}

/// Persistent 16-way HAMT mapping `base_pos: u32 -> Option<Entry>` for base overwrites
/// (`Some(entry)`) and tombstones (`None`) inside `MapRepr::Overlay`.
/// Uses 4-bit nibbles of `pos` (collision-free over `u32`).
#[derive(Clone)]
enum PosChild {
    Leaf { pos: u32, entry: Option<Entry> },
    Branch(Arc<PosBranch>),
}

const POS_INLINE_CAP: usize = 4;

#[derive(Clone)]
#[allow(clippy::large_enum_variant)]
enum PosChildren {
    Inline {
        len: u8,
        items: [Option<PosChild>; POS_INLINE_CAP],
    },
    Heap(Box<[PosChild]>),
}

impl PosChildren {
    #[inline]
    fn new() -> Self {
        Self::Inline {
            len: 0,
            items: [None, None, None, None],
        }
    }

    #[inline]
    fn get(&self, idx: usize) -> &PosChild {
        match self {
            Self::Inline { items, .. } => items[idx].as_ref().expect("valid inline PosChild"),
            Self::Heap(slice) => &slice[idx],
        }
    }

    #[inline]
    fn get_mut(&mut self, idx: usize) -> &mut PosChild {
        match self {
            Self::Inline { items, .. } => items[idx].as_mut().expect("valid inline PosChild"),
            Self::Heap(slice) => &mut slice[idx],
        }
    }

    fn insert(&mut self, idx: usize, child: PosChild) {
        match self {
            Self::Inline { len, items } => {
                let n = *len as usize;
                if n < POS_INLINE_CAP {
                    for i in (idx..n).rev() {
                        items[i + 1] = items[i].take();
                    }
                    items[idx] = Some(child);
                    *len = (n + 1) as u8;
                    return;
                }
                let mut vec = Vec::with_capacity(n + 1);
                for slot in items.iter_mut().take(idx) {
                    vec.push(slot.take().expect("valid inline PosChild"));
                }
                vec.push(child);
                for slot in items.iter_mut().skip(idx).take(n - idx) {
                    vec.push(slot.take().expect("valid inline PosChild"));
                }
                *self = Self::Heap(vec.into_boxed_slice());
            }
            Self::Heap(slice) => {
                let old = std::mem::replace(slice, Box::new([]));
                let mut vec = old.into_vec();
                vec.insert(idx, child);
                *slice = vec.into_boxed_slice();
            }
        }
    }

    fn for_each(&self, f: &mut impl FnMut(&PosChild)) {
        match self {
            Self::Inline { len, items } => {
                for slot in items.iter().take(*len as usize) {
                    f(slot.as_ref().expect("valid inline PosChild"));
                }
            }
            Self::Heap(slice) => {
                for child in slice.iter() {
                    f(child);
                }
            }
        }
    }

    fn extra_storage_bytes(&self) -> usize {
        let mut total = match self {
            Self::Inline { .. } => 0,
            Self::Heap(slice) => slice.len() * std::mem::size_of::<PosChild>(),
        };
        self.for_each(&mut |c| {
            if let PosChild::Branch(b) = c {
                total += b.storage_bytes();
            }
        });
        total
    }
}

#[derive(Clone)]
struct PosBranch {
    bitmap: u16,
    children: PosChildren,
}

impl PosBranch {
    #[inline]
    fn new_empty() -> Self {
        Self {
            bitmap: 0,
            children: PosChildren::new(),
        }
    }

    #[inline]
    fn bit_pos(key: u32, shift: u32) -> u16 {
        1u16 << ((key >> shift) & 0xF)
    }

    #[inline]
    fn dense_index(&self, bit: u16) -> usize {
        (self.bitmap & (bit - 1)).count_ones() as usize
    }

    /// Returns `None` if `pos` is untouched in `base`, `Some(Some(entry))` if overwritten,
    /// or `Some(None)` if tombstoned (deleted from `base`).
    fn get(&self, pos: u32, shift: u32) -> Option<Option<&Entry>> {
        let mut cur = self;
        let mut s = shift;
        loop {
            let bit = Self::bit_pos(pos, s);
            if (cur.bitmap & bit) == 0 {
                return None;
            }
            match cur.children.get(cur.dense_index(bit)) {
                PosChild::Leaf { pos: p, entry } => {
                    return (*p == pos).then_some(entry.as_ref());
                }
                PosChild::Branch(branch) => {
                    cur = branch;
                    s += 4;
                }
            }
        }
    }

    fn insert(
        node: &mut Arc<PosBranch>,
        pos: u32,
        entry: Option<Entry>,
        shift: u32,
    ) -> Option<Option<Entry>> {
        let branch = Arc::make_mut(node);
        let bit = Self::bit_pos(pos, shift);
        let idx = branch.dense_index(bit);
        if (branch.bitmap & bit) == 0 {
            branch.bitmap |= bit;
            branch.children.insert(idx, PosChild::Leaf { pos, entry });
            return None;
        }
        match branch.children.get_mut(idx) {
            PosChild::Leaf { pos: existing_pos, entry: existing_entry } => {
                if *existing_pos == pos {
                    return Some(std::mem::replace(existing_entry, entry));
                }
                let old_pos = *existing_pos;
                let old_entry = existing_entry.clone();
                let mut child = Arc::new(Self::new_empty());
                Self::insert(&mut child, old_pos, old_entry, shift + 4);
                Self::insert(&mut child, pos, entry, shift + 4);
                *branch.children.get_mut(idx) = PosChild::Branch(child);
                None
            }
            PosChild::Branch(child) => Self::insert(child, pos, entry, shift + 4),
        }
    }

    fn for_each(&self, f: &mut impl FnMut(u32, Option<&Entry>)) {
        self.children.for_each(&mut |child| match child {
            PosChild::Leaf { pos, entry } => f(*pos, entry.as_ref()),
            PosChild::Branch(branch) => branch.for_each(f),
        });
    }

    fn storage_bytes(&self) -> usize {
        std::mem::size_of::<PosBranch>() + self.children.extra_storage_bytes()
    }
}

/// Persistent 16-way HAMT mapping `key_hash: u64 -> added_idx: u32` for newly added
/// keys inside `MapRepr::Overlay`, with collision-bucket support.
#[derive(Clone)]
enum HashLeaf {
    Single { hash: u64, idx: u32 },
    Collision { hash: u64, indices: Vec<u32> },
}

#[derive(Clone)]
enum HashChild {
    Leaf(HashLeaf),
    Branch(Arc<HashBranch>),
}

#[derive(Clone)]
struct HashBranch {
    bitmap: u16,
    children: Vec<HashChild>,
}

impl HashBranch {
    #[inline]
    fn bit_pos(hash: u64, shift: u32) -> u16 {
        1u16 << (((hash >> shift) & 0xF) as u32)
    }

    #[inline]
    fn dense_index(&self, bit: u16) -> usize {
        (self.bitmap & (bit - 1)).count_ones() as usize
    }

    fn get<'a>(
        &self,
        hash: u64,
        shift: u32,
        entries: &'a EntryTree,
        mut matches_key: impl FnMut(&Value) -> bool,
    ) -> Option<(u32, &'a Entry)> {
        let mut cur = self;
        let mut s = shift;
        loop {
            let bit = Self::bit_pos(hash, s);
            if (cur.bitmap & bit) == 0 {
                return None;
            }
            match &cur.children[cur.dense_index(bit)] {
                HashChild::Leaf(HashLeaf::Single { hash: h, idx }) => {
                    if *h != hash {
                        return None;
                    }
                    let entry = entries.get(*idx as usize)?.as_ref()?;
                    return matches_key(&entry.0).then_some((*idx, entry));
                }
                HashChild::Leaf(HashLeaf::Collision { hash: h, indices }) => {
                    if *h != hash {
                        return None;
                    }
                    for &idx in indices {
                        if let Some(Some(entry)) = entries.get(idx as usize) {
                            if matches_key(&entry.0) {
                                return Some((idx, entry));
                            }
                        }
                    }
                    return None;
                }
                HashChild::Branch(branch) => {
                    cur = branch;
                    s += 4;
                }
            }
        }
    }

    fn insert(node: &mut Arc<HashBranch>, hash: u64, idx: u32, shift: u32) {
        let branch = Arc::make_mut(node);
        let bit = Self::bit_pos(hash, shift);
        let dense = branch.dense_index(bit);
        if (branch.bitmap & bit) == 0 {
            branch.bitmap |= bit;
            branch
                .children
                .insert(dense, HashChild::Leaf(HashLeaf::Single { hash, idx }));
            return;
        }
        match &mut branch.children[dense] {
            HashChild::Leaf(leaf) => match leaf {
                HashLeaf::Single { hash: h2, idx: idx2 } if *h2 == hash => {
                    let prev = *idx2;
                    *leaf = HashLeaf::Collision {
                        hash,
                        indices: vec![prev, idx],
                    };
                }
                HashLeaf::Collision { hash: h2, indices } if *h2 == hash => {
                    indices.push(idx);
                }
                other => {
                    let existing = other.clone();
                    let mut child = Arc::new(HashBranch {
                        bitmap: 0,
                        children: Vec::with_capacity(2),
                    });
                    match existing {
                        HashLeaf::Single { hash: h2, idx: idx2 } => {
                            Self::insert(&mut child, h2, idx2, shift + 4);
                        }
                        HashLeaf::Collision { hash: h2, indices } => {
                            for idx2 in indices {
                                Self::insert(&mut child, h2, idx2, shift + 4);
                            }
                        }
                    }
                    Self::insert(&mut child, hash, idx, shift + 4);
                    branch.children[dense] = HashChild::Branch(child);
                }
            },
            HashChild::Branch(child) => Self::insert(child, hash, idx, shift + 4),
        }
    }

    fn remove(node: &mut Arc<HashBranch>, hash: u64, target_idx: u32, shift: u32) -> bool {
        let bit = Self::bit_pos(hash, shift);
        if (node.bitmap & bit) == 0 {
            return false;
        }
        let branch = Arc::make_mut(node);
        let dense = branch.dense_index(bit);
        let mut drop_child = false;
        let removed = match &mut branch.children[dense] {
            HashChild::Leaf(leaf) => match leaf {
                HashLeaf::Single { hash: h2, idx } if *h2 == hash && *idx == target_idx => {
                    drop_child = true;
                    true
                }
                HashLeaf::Collision { hash: h2, indices } if *h2 == hash => {
                    if let Some(pos) = indices.iter().position(|&x| x == target_idx) {
                        indices.swap_remove(pos);
                        if indices.is_empty() {
                            drop_child = true;
                        } else if indices.len() == 1 {
                            let sole = indices[0];
                            *leaf = HashLeaf::Single { hash, idx: sole };
                        }
                        true
                    } else {
                        false
                    }
                }
                _ => false,
            },
            HashChild::Branch(child) => {
                let ok = Self::remove(child, hash, target_idx, shift + 4);
                if ok && child.bitmap == 0 {
                    drop_child = true;
                }
                ok
            }
        };
        if drop_child {
            branch.bitmap &= !bit;
            branch.children.remove(dense);
        }
        removed
    }

    fn storage_bytes(&self) -> usize {
        std::mem::size_of::<HashBranch>()
            + self.children.capacity() * std::mem::size_of::<HashChild>()
            + self
                .children
                .iter()
                .map(|c| match c {
                    HashChild::Leaf(HashLeaf::Single { .. }) => 0,
                    HashChild::Leaf(HashLeaf::Collision { indices, .. }) => {
                        indices.capacity() * std::mem::size_of::<u32>()
                    }
                    HashChild::Branch(b) => b.storage_bytes(),
                })
                .sum::<usize>()
    }
}

#[inline]
fn adjust_ordinal(removed: &[u32], ordinal: usize) -> usize {
    if removed.is_empty() {
        return ordinal;
    }
    let mut lo = 0usize;
    let mut hi = removed.len();
    while lo < hi {
        let mid = (lo + hi) / 2;
        if (removed[mid] as usize) - mid <= ordinal {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    ordinal + lo
}

#[inline]
fn insert_sorted_unique(vec: &mut Vec<u32>, val: u32) {
    if let Err(pos) = vec.binary_search(&val) {
        vec.insert(pos, val);
    }
}

#[inline]
fn base_ordinal_of(base: &OrderedMapInner, pos: usize) -> usize {
    match &base.index {
        Some(index) if index.len != base.entries.len() => index.prefix(pos) as usize,
        _ => pos,
    }
}

/// Persistent O(log N) overlay promoted from `DeltaNode` when a shared `Large` map
/// exceeds `DELTA_CAP` edits. Never clones `base`'s flat hash index on insert, overwrite,
/// or remove (tombstones are tracked in `overwrites` and compacted only at high dead ratio).
#[derive(Clone)]
struct Overlay {
    overwrites: Option<Arc<PosBranch>>,
    added_entries: EntryTree,
    added_index: Option<Arc<HashBranch>>,
    removed_base_ordinals: Arc<Vec<u32>>,
    removed_added_indices: Arc<Vec<u32>>,
}

impl Overlay {
    fn new() -> Self {
        Self {
            overwrites: None,
            added_entries: EntryTree::default(),
            added_index: None,
            removed_base_ordinals: Arc::new(Vec::new()),
            removed_added_indices: Arc::new(Vec::new()),
        }
    }

    fn from_delta(base_entries: u32, head: &DeltaNode) -> Self {
        let mut stack_chain: [Option<&DeltaNode>; DELTA_CAP] = [None; DELTA_CAP];
        let mut overflow_chain: Vec<&DeltaNode> = Vec::new();
        let mut count = 0usize;
        let mut cur: Option<&DeltaNode> = Some(head);
        while let Some(d) = cur {
            if count < DELTA_CAP {
                stack_chain[count] = Some(d);
            } else {
                overflow_chain.push(d);
            }
            count += 1;
            cur = d.prev.as_deref();
        }
        let mut ov = Self::new();
        let mut apply = |d: &DeltaNode| {
            if d.pos < base_entries {
                ov.put_overwrite(d.pos, Some(d.entry.clone()));
            } else {
                let added_idx = (d.pos - base_entries) as usize;
                if added_idx < ov.added_entries.len() {
                    *ov.added_entries.get_mut(added_idx).unwrap() = Some(d.entry.clone());
                } else {
                    debug_assert_eq!(added_idx, ov.added_entries.len());
                    ov.added_entries.push(Some(d.entry.clone()));
                    ov.insert_added_index(d.key_hash, added_idx as u32);
                }
            }
        };
        for d in overflow_chain.iter().rev() {
            apply(d);
        }
        let stack_len = count.min(DELTA_CAP);
        for d in stack_chain[..stack_len].iter().rev() {
            apply(d.unwrap());
        }
        ov
    }

    #[inline]
    fn get_overwrite(&self, pos: u32) -> Option<Option<&Entry>> {
        self.overwrites.as_deref()?.get(pos, 0)
    }

    #[inline]
    fn is_base_tombstoned(&self, pos: u32) -> bool {
        matches!(self.get_overwrite(pos), Some(None))
    }

    #[inline]
    fn entry_at<'a>(&'a self, base: &'a OrderedMapInner, position: usize) -> Option<&'a Entry> {
        match self.get_overwrite(position as u32) {
            Some(Some(entry)) => Some(entry),
            Some(None) => None,
            None => base.entry_at(position),
        }
    }

    #[inline]
    fn live_base_len(&self, base: &OrderedMapInner) -> usize {
        base.len() - self.removed_base_ordinals.len()
    }

    #[inline]
    fn live_added_len(&self) -> usize {
        self.added_entries.len() - self.removed_added_indices.len()
    }

    #[inline]
    fn total_len(&self, base: &OrderedMapInner) -> usize {
        self.live_base_len(base) + self.live_added_len()
    }

    #[inline]
    fn should_compact(&self, base: &OrderedMapInner) -> bool {
        let dead = self.removed_base_ordinals.len() + self.removed_added_indices.len();
        dead >= 4096 && dead * 2 >= base.len() + self.added_entries.len()
    }

    #[inline]
    fn put_overwrite(&mut self, pos: u32, entry: Option<Entry>) -> Option<Option<Entry>> {
        let root = self
            .overwrites
            .get_or_insert_with(|| Arc::new(PosBranch::new_empty()));
        PosBranch::insert(root, pos, entry, 0)
    }

    #[inline]
    fn insert_added_index(&mut self, hash: u64, idx: u32) {
        let root = self.added_index.get_or_insert_with(|| {
            Arc::new(HashBranch {
                bitmap: 0,
                children: Vec::with_capacity(4),
            })
        });
        HashBranch::insert(root, hash, idx, 0);
    }

    #[inline]
    fn remove_added_index(&mut self, hash: u64, idx: u32) {
        if let Some(root) = self.added_index.as_mut() {
            HashBranch::remove(root, hash, idx, 0);
        }
    }

    #[inline]
    fn push_added(&mut self, key: Value, value: Value) {
        let h = hash_value_key(&key);
        let idx = self.added_entries.len() as u32;
        self.added_entries.push(Some((key, value)));
        self.insert_added_index(h, idx);
    }

    #[inline]
    fn find_added(&self, key: &Value) -> Option<(u32, &Entry)> {
        let root = self.added_index.as_deref()?;
        let h = hash_value_key(key);
        root.get(h, 0, &self.added_entries, |k| k == key)
    }

    #[inline]
    fn find_added_text(&self, key: &str) -> Option<(u32, &Entry)> {
        let root = self.added_index.as_deref()?;
        let h = hash_map_key(crate::sum_layout::MapKey::Text(key));
        root.get(h, 0, &self.added_entries, |k| matches!(k, Value::Text(t) if t == key))
    }

    fn storage_bytes(&self) -> usize {
        std::mem::size_of::<Overlay>()
            + self.overwrites.as_deref().map_or(0, PosBranch::storage_bytes)
            + self.added_entries.storage_bytes()
            + self.added_index.as_deref().map_or(0, HashBranch::storage_bytes)
            + (self.removed_base_ordinals.capacity() + self.removed_added_indices.capacity())
                * std::mem::size_of::<u32>()
    }

    fn materialize(&self, base: &OrderedMapInner) -> OrderedMapInner {
        if self.removed_base_ordinals.is_empty() && self.removed_added_indices.is_empty() {
            let mut inner = base.clone();
            if let Some(overwrites) = self.overwrites.as_deref() {
                overwrites.for_each(&mut |pos, entry| {
                    if let Some(e) = entry {
                        *inner.entries.get_mut(pos as usize).unwrap() = Some(e.clone());
                    }
                });
            }
            if !self.added_entries.is_empty() {
                let mut added = Vec::with_capacity(self.added_entries.len());
                self.added_entries.root.collect_some(&mut added);
                for (k, v) in added {
                    let (position, slot, _) = inner.probe(&k);
                    inner.put_probed(k, v, position, slot);
                }
            }
            return inner;
        }
        let mut compacted = Vec::with_capacity(self.total_len(base));
        let added_root = (!self.added_entries.is_empty()).then_some(&self.added_entries.root);
        let iter = MapIter::from_root(
            &base.entries.root,
            IterOverlay::Overlay {
                overwrites: self.overwrites.as_deref(),
                added_root,
            },
        );
        for entry in iter {
            compacted.push(entry.clone());
        }
        let len = compacted.len();
        let mut inner = OrderedMapInner {
            entries: EntryTree::from_entries(compacted),
            index: None,
            unique_keys: base.unique_keys,
        };
        if len > SMALL_MAP_LIMIT {
            inner.rebuild();
        }
        inner
    }
}

#[derive(Clone)]
enum MapRepr {
    Small(Arc<SmallOrderedMap>),
    Large(Arc<OrderedMapInner>),
    Delta {
        base: Arc<OrderedMapInner>,
        head: Arc<DeltaNode>,
    },
    Overlay {
        base: Arc<OrderedMapInner>,
        overlay: Arc<Overlay>,
    },
}

#[derive(Clone, Default)]
pub struct OrderedMap {
    repr: Option<MapRepr>,
}

#[derive(Clone)]
struct Index {
    slots: Vec<u32>,
    // Fenwick tree of occupied entries, used only for ordinal access after
    // deletion. Ordered iteration itself walks the entry tree directly.
    order: Vec<u32>,
    len: usize,
}

pub struct UpdateWork<'a> {
    pub value: Option<&'a Value>,
    pub position: Option<usize>,
    pub slot: usize,
    pub probes: usize,
    pub rebuild: bool,
    pub allocates: bool,
}

impl OrderedMap {
    #[inline]
    #[cfg(test)]
    fn inner_ref(&self) -> Option<&OrderedMapInner> {
        match self.repr.as_ref()? {
            MapRepr::Large(arc) => Some(arc),
            MapRepr::Delta { base, .. } | MapRepr::Overlay { base, .. } => Some(base),
            MapRepr::Small(_) => None,
        }
    }

    /// True when this map is empty or uniquely owned (in-place mutation avoids CoW clone).
    #[inline]
    pub fn is_unique(&self) -> bool {
        match self.repr.as_ref() {
            None => true,
            Some(MapRepr::Small(arc)) => Arc::strong_count(arc) == 1,
            Some(MapRepr::Large(arc)) => Arc::strong_count(arc) == 1,
            Some(MapRepr::Delta { head, .. }) => Arc::strong_count(head) == 1,
            Some(MapRepr::Overlay { overlay, .. }) => Arc::strong_count(overlay) == 1,
        }
    }

    #[inline]
    pub fn has_unique_keys(&self) -> bool {
        match self.repr.as_ref() {
            None => true,
            Some(MapRepr::Small(small)) => small.unique_keys,
            Some(MapRepr::Large(inner)) => inner.unique_keys,
            Some(MapRepr::Delta { base, .. } | MapRepr::Overlay { base, .. }) => base.unique_keys,
        }
    }

    #[inline]
    pub fn len(&self) -> usize {
        match self.repr.as_ref() {
            None => 0,
            Some(MapRepr::Small(small)) => small.len as usize,
            Some(MapRepr::Large(inner)) => inner.len(),
            Some(MapRepr::Delta { base, head }) => base.len() + head.added as usize,
            Some(MapRepr::Overlay { base, overlay }) => overlay.total_len(base),
        }
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[inline]
    pub fn storage_bytes(&self) -> usize {
        match self.repr.as_ref() {
            None => 0,
            Some(MapRepr::Small(_)) => std::mem::size_of::<SmallOrderedMap>(),
            Some(MapRepr::Large(inner)) => inner.storage_bytes(),
            Some(MapRepr::Delta { base, head }) => {
                base.storage_bytes() + head.depth as usize * std::mem::size_of::<DeltaNode>()
            }
            Some(MapRepr::Overlay { base, overlay }) => {
                base.storage_bytes() + overlay.storage_bytes()
            }
        }
    }

    pub fn iter(&self) -> MapIter<'_> {
        self.into_iter()
    }

    pub fn values_mut(&mut self) -> impl Iterator<Item = &mut Value> {
        match &self.repr {
            Some(MapRepr::Delta { base, head }) => {
                let inner = head.materialize(base);
                self.repr = Some(MapRepr::Large(Arc::new(inner)));
            }
            Some(MapRepr::Overlay { base, overlay }) => {
                let inner = overlay.materialize(base);
                self.repr = Some(MapRepr::Large(Arc::new(inner)));
            }
            _ => {}
        }
        let mut out = Vec::new();
        match self.repr.as_mut() {
            None => {}
            Some(MapRepr::Small(arc)) => {
                let small = Arc::make_mut(arc);
                let len = small.len as usize;
                out.reserve(len);
                for entry in &mut small.items[..len] {
                    if let Some((_, value)) = entry.as_mut() {
                        out.push(value);
                    }
                }
            }
            Some(MapRepr::Large(arc)) => {
                let inner = Arc::make_mut(arc);
                out.reserve(inner.entries.len());
                inner.entries.root.collect_values_mut(&mut out);
            }
            Some(MapRepr::Delta { .. } | MapRepr::Overlay { .. }) => unreachable!(),
        }
        out.into_iter()
    }

    pub fn at(&self, ordinal: usize) -> Option<&Entry> {
        match self.repr.as_ref()? {
            MapRepr::Small(small) => small.as_slice().get(ordinal)?.as_ref(),
            MapRepr::Large(inner) => {
                if ordinal >= inner.len() {
                    return None;
                }
                let pos = match &inner.index {
                    Some(index) if index.len != inner.entries.len() => index.position(ordinal),
                    _ => ordinal,
                };
                inner.entry_at(pos)
            }
            MapRepr::Delta { base, head } => {
                if ordinal < base.len() {
                    let pos = match &base.index {
                        Some(index) if index.len != base.entries.len() => index.position(ordinal),
                        _ => ordinal,
                    };
                    head.entry_at(base, pos)
                } else {
                    let added_idx = ordinal - base.len();
                    if added_idx < head.added as usize {
                        head.find_delta(base.entries.len() as u32 + added_idx as u32)
                    } else {
                        None
                    }
                }
            }
            MapRepr::Overlay { base, overlay } => {
                let live_base = overlay.live_base_len(base);
                if ordinal < live_base {
                    let base_ord = adjust_ordinal(&overlay.removed_base_ordinals, ordinal);
                    let pos = match &base.index {
                        Some(index) if index.len != base.entries.len() => index.position(base_ord),
                        _ => base_ord,
                    };
                    overlay.entry_at(base, pos)
                } else {
                    let added_ord = ordinal - live_base;
                    if added_ord >= overlay.live_added_len() {
                        return None;
                    }
                    let added_idx = adjust_ordinal(&overlay.removed_added_indices, added_ord);
                    overlay.added_entries.get(added_idx)?.as_ref()
                }
            }
        }
    }

    #[inline]
    pub fn get(&self, key: &Value) -> Option<&Value> {
        match self.repr.as_ref()? {
            MapRepr::Small(small) => small
                .probe(key)
                .0
                .map(|position| &small.items[position].as_ref().unwrap().1),
            MapRepr::Large(inner) => inner.get_value(key),
            MapRepr::Delta { base, head } => {
                if let Some(position) = base.probe(key).0 {
                    Some(&head.entry_at(base, position).unwrap().1)
                } else {
                    head.find_added(key, base.entries.len() as u32)
                        .map(|(_, entry)| &entry.1)
                }
            }
            MapRepr::Overlay { base, overlay } => {
                if let Some(position) = base.probe(key).0 {
                    if let Some(entry) = overlay.entry_at(base, position) {
                        return Some(&entry.1);
                    }
                }
                overlay.find_added(key).map(|(_, entry)| &entry.1)
            }
        }
    }

    /// Preflight cost for the actual lookup.
    #[inline]
    pub fn get_text(&self, key: &str) -> Option<&Value> {
        match self.repr.as_ref()? {
            MapRepr::Small(small) => {
                let position = small.probe_text(key)?;
                Some(&small.items[position].as_ref().unwrap().1)
            }
            MapRepr::Large(inner) => inner.get_text_value(key),
            MapRepr::Delta { base, head } => {
                if let Some(position) = base.probe_text(key) {
                    Some(&head.entry_at(base, position).unwrap().1)
                } else {
                    head.find_added_text(key, base.entries.len() as u32)
                        .map(|(_, entry)| &entry.1)
                }
            }
            MapRepr::Overlay { base, overlay } => {
                if let Some(position) = base.probe_text(key) {
                    if let Some(entry) = overlay.entry_at(base, position) {
                        return Some(&entry.1);
                    }
                }
                overlay.find_added_text(key).map(|(_, entry)| &entry.1)
            }
        }
    }

    pub fn lookup_work(&self, key: &Value) -> (Option<&Value>, usize) {
        match self.repr.as_ref() {
            None => (None, 0),
            Some(MapRepr::Small(small)) => {
                let (position, _, probes) = small.probe(key);
                (
                    position.map(|position| &small.items[position].as_ref().unwrap().1),
                    probes,
                )
            }
            Some(MapRepr::Large(inner)) => {
                let (position, _, probes) = inner.probe(key);
                (
                    position.map(|position| &inner.entry_at(position).unwrap().1),
                    probes,
                )
            }
            Some(MapRepr::Delta { base, head }) => {
                let (position, _, probes) = base.probe(key);
                if let Some(position) = position {
                    (Some(&head.entry_at(base, position).unwrap().1), probes)
                } else if let Some((_, entry)) = head.find_added(key, base.entries.len() as u32) {
                    (Some(&entry.1), probes + 1)
                } else {
                    (None, probes)
                }
            }
            Some(MapRepr::Overlay { base, overlay }) => {
                let (position, _, probes) = base.probe(key);
                if let Some(position) = position {
                    if let Some(entry) = overlay.entry_at(base, position) {
                        return (Some(&entry.1), probes);
                    }
                }
                if let Some((_, entry)) = overlay.find_added(key) {
                    (Some(&entry.1), probes + 1)
                } else {
                    (None, probes)
                }
            }
        }
    }

    pub fn update_work(&self, key: &Value, inserting: bool) -> UpdateWork<'_> {
        let Some(repr) = self.repr.as_ref() else {
            return UpdateWork {
                value: None,
                position: None,
                slot: 0,
                probes: 0,
                rebuild: false,
                allocates: inserting,
            };
        };
        let shared = !self.is_unique();
        match repr {
            MapRepr::Small(small) => {
                let (position, slot, probes) = small.probe(key);
                let allocates = shared
                    || (inserting && position.is_none() && small.len as usize == SMALL_INLINE_CAP);
                UpdateWork {
                    value: position.map(|position| &small.items[position].as_ref().unwrap().1),
                    position,
                    slot,
                    probes,
                    rebuild: false,
                    allocates,
                }
            }
            MapRepr::Large(inner) => {
                let (position, slot, probes) = inner.probe(key);
                let rebuild = match (&inner.index, inserting, position) {
                    (Some(index), true, None) => inner.entries.len() * 2 >= index.slots.len(),
                    (None, true, None) => inner.entries.len() == SMALL_MAP_LIMIT,
                    (Some(index), false, Some(_)) => (index.len - 1) * 2 <= inner.entries.len(),
                    _ => false,
                };
                let allocates = shared
                    || (inserting
                        && position.is_none()
                        && (inner.entries.will_allocate_on_push()
                            || inner
                                .index
                                .as_ref()
                                .is_some_and(|index| index.order.len() == index.order.capacity())))
                    || rebuild;
                UpdateWork {
                    value: position.map(|position| &inner.entry_at(position).unwrap().1),
                    position,
                    slot,
                    probes,
                    rebuild,
                    allocates,
                }
            }
            MapRepr::Delta { base, head } => {
                let inner = base;
                let (base_pos, slot, probes) = inner.probe(key);
                let (position, value) = if let Some(pos) = base_pos {
                    (Some(pos), Some(&head.entry_at(base, pos).unwrap().1))
                } else if let Some((apos, entry)) = head.find_added(key, base.entries.len() as u32) {
                    (Some(apos as usize), Some(&entry.1))
                } else {
                    (None, None)
                };
                let rebuild = match (&inner.index, inserting, position) {
                    (Some(index), false, Some(_)) => (index.len + head.added as usize).saturating_sub(1) * 2 <= inner.entries.len() + head.added as usize,
                    _ => false,
                };
                UpdateWork {
                    value,
                    position,
                    slot,
                    probes,
                    rebuild,
                    allocates: true,
                }
            }
            MapRepr::Overlay { base, overlay } => {
                let inner = base;
                let (base_pos, slot, probes) = inner.probe(key);
                let (position, value) = if let Some(pos) = base_pos
                    .filter(|&p| !overlay.is_base_tombstoned(p as u32))
                {
                    (Some(pos), Some(&overlay.entry_at(base, pos).unwrap().1))
                } else if let Some((idx, entry)) = overlay.find_added(key) {
                    (Some(base.entries.len() + idx as usize), Some(&entry.1))
                } else {
                    (None, None)
                };
                let rebuild = false;
                UpdateWork {
                    value,
                    position,
                    slot,
                    probes,
                    rebuild,
                    allocates: true,
                }
            }
        }
    }

    pub fn ordinal_work(&self) -> usize {
        match self.repr.as_ref() {
            None | Some(MapRepr::Small(_)) => 1,
            Some(MapRepr::Large(inner)) => {
                if inner.len() == inner.entries.len() {
                    1
                } else {
                    inner.entries.len().ilog2() as usize + 1
                }
            }
            Some(MapRepr::Delta { base, .. } | MapRepr::Overlay { base, .. }) => {
                if base.len() == base.entries.len() {
                    1
                } else {
                    base.entries.len().ilog2() as usize + 1
                }
            }
        }
    }

    #[inline]
    pub fn put(&mut self, key: Value, value: Value) {
        match &mut self.repr {
            Some(MapRepr::Large(arc)) => {
                if let Some(inner) = Arc::get_mut(arc) {
                    let (position, slot, _) = inner.probe(&key);
                    inner.put_probed(key, value, position, slot);
                    return;
                }
                let (position, _, _) = arc.probe(&key);
                if let Some(pos) = position {
                    // Existing-key overwrite on a shared map: the key set and order
                    // are unchanged, so zero-copy share `Arc<Index>` and path-copy only
                    // O(log_8 N) nodes in `EntryTree` without entering `Delta`/`Overlay`.
                    let mut inner = (**arc).clone();
                    inner.entries.set_cow_discard(pos, (key, value));
                    *arc = Arc::new(inner);
                    return;
                }
                let base = Arc::clone(arc);
                let head = DeltaNode::root_insert(base.entries.len() as u32, (key, value));
                self.repr = Some(MapRepr::Delta {
                    base,
                    head: Arc::new(head),
                });
                return;
            }
            Some(MapRepr::Delta { base, head }) => {
                let base_entries = base.entries.len() as u32;
                let (position, _, _) = base.probe(&key);
                let existing_pos = position
                    .map(|p| p as u32)
                    .or_else(|| head.find_added(&key, base_entries).map(|(p, _)| p));
                if let Some(pos_u32) = existing_pos {
                    if let Some(delta) = Arc::get_mut(head) {
                        if delta.pos == pos_u32 {
                            delta.entry.1 = value;
                            return;
                        }
                    }
                    if (head.depth as usize) < DELTA_CAP {
                        let depth = head.depth + 1;
                        let added = head.added;
                        let pos_mask = head.pos_mask | (1u64 << (pos_u32 & 63));
                        let key_hash = if pos_u32 >= base_entries { hash_value_key(&key) } else { 0 };
                        let key_mask = head.key_mask;
                        let Some(MapRepr::Delta { base, head: prev }) = self.repr.take() else {
                            unreachable!()
                        };
                        self.repr = Some(MapRepr::Delta {
                            base,
                            head: Arc::new(DeltaNode {
                                prev: Some(prev),
                                pos_mask,
                                key_mask,
                                key_hash,
                                pos: pos_u32,
                                added,
                                depth,
                                entry: (key, value),
                            }),
                        });
                    } else {
                        let mut ov = Overlay::from_delta(base_entries, head);
                        if pos_u32 < base_entries {
                            ov.put_overwrite(pos_u32, Some((key, value)));
                        } else {
                            *ov.added_entries
                                .get_mut((pos_u32 - base_entries) as usize)
                                .unwrap() = Some((key, value));
                        }
                        let base = Arc::clone(base);
                        self.repr = Some(MapRepr::Overlay {
                            base,
                            overlay: Arc::new(ov),
                        });
                    }
                    return;
                }
                if (head.depth as usize) < DELTA_CAP {
                    let pos_u32 = base_entries + head.added as u32;
                    let added = head.added + 1;
                    let depth = head.depth + 1;
                    let key_hash = hash_value_key(&key);
                    let pos_mask = head.pos_mask | (1u64 << (pos_u32 & 63));
                    let key_mask = head.key_mask | (1u64 << (key_hash & 63));
                    let Some(MapRepr::Delta { base, head: prev }) = self.repr.take() else {
                        unreachable!()
                    };
                    self.repr = Some(MapRepr::Delta {
                        base,
                        head: Arc::new(DeltaNode {
                            prev: Some(prev),
                            pos_mask,
                            key_mask,
                            key_hash,
                            pos: pos_u32,
                            added,
                            depth,
                            entry: (key, value),
                        }),
                    });
                    return;
                }
                let mut ov = Overlay::from_delta(base_entries, head);
                ov.push_added(key, value);
                let base = Arc::clone(base);
                self.repr = Some(MapRepr::Overlay {
                    base,
                    overlay: Arc::new(ov),
                });
                return;
            }
            Some(MapRepr::Overlay { base, overlay }) => {
                let base_pos = base.probe(&key).0;
                let ov = Arc::make_mut(overlay);
                if let Some(pos) = base_pos.filter(|&p| !ov.is_base_tombstoned(p as u32)) {
                    ov.put_overwrite(pos as u32, Some((key, value)));
                } else if let Some((idx, _)) = ov.find_added(&key) {
                    *ov.added_entries.get_mut(idx as usize).unwrap() = Some((key, value));
                } else {
                    ov.push_added(key, value);
                }
                return;
            }
            _ => {}
        }
        let _ = self.put_returning_old(key, value);
    }

    /// Insert or overwrite `key`, returning the previous value if `key` was already present.
    pub fn put_returning_old(&mut self, key: Value, value: Value) -> Option<Value> {
        match &mut self.repr {
            None => {
                self.repr = Some(MapRepr::Small(Arc::new(SmallOrderedMap::single(key, value))));
                None
            }
            Some(MapRepr::Small(arc)) => {
                let (position, _, _) = arc.probe(&key);
                if let Some(pos) = position {
                    let small = Arc::make_mut(arc);
                    return Some(std::mem::replace(
                        &mut small.items[pos].as_mut().unwrap().1,
                        value,
                    ));
                }
                if (arc.len as usize) < SMALL_INLINE_CAP {
                    let small = Arc::make_mut(arc);
                    small.push((key, value));
                    return None;
                }
                self.promote_small_with((key, value));
                None
            }
            Some(MapRepr::Large(arc)) => {
                if let Some(inner) = Arc::get_mut(arc) {
                    let (position, slot, _) = inner.probe(&key);
                    return inner.put_probed_returning_old(key, value, position, slot);
                }
                let (position, _, _) = arc.probe(&key);
                if let Some(pos) = position {
                    let mut inner = (**arc).clone();
                    let old = inner.entries.set_cow(pos, (key, value)).map(|(_, v)| v);
                    *arc = Arc::new(inner);
                    return old;
                }
                let base = Arc::clone(arc);
                let head = DeltaNode::root_insert(base.entries.len() as u32, (key, value));
                self.repr = Some(MapRepr::Delta {
                    base,
                    head: Arc::new(head),
                });
                None
            }
            Some(MapRepr::Delta { base, head }) => {
                let base_entries = base.entries.len() as u32;
                let (position, _, _) = base.probe(&key);
                let existing = if let Some(pos) = position {
                    Some((pos as u32, head.entry_at(base, pos).unwrap().1.clone()))
                } else {
                    head.find_added(&key, base_entries).map(|(p, e)| (p, e.1.clone()))
                };
                if let Some((pos_u32, old)) = existing {
                    if let Some(delta) = Arc::get_mut(head) {
                        if delta.pos == pos_u32 {
                            delta.entry.1 = value;
                            return Some(old);
                        }
                    }
                    if (head.depth as usize) < DELTA_CAP {
                        let depth = head.depth + 1;
                        let added = head.added;
                        let pos_mask = head.pos_mask | (1u64 << (pos_u32 & 63));
                        let key_hash = if pos_u32 >= base_entries { hash_value_key(&key) } else { 0 };
                        let key_mask = head.key_mask;
                        let Some(MapRepr::Delta { base, head: prev }) = self.repr.take() else {
                            unreachable!()
                        };
                        self.repr = Some(MapRepr::Delta {
                            base,
                            head: Arc::new(DeltaNode {
                                prev: Some(prev),
                                pos_mask,
                                key_mask,
                                key_hash,
                                pos: pos_u32,
                                added,
                                depth,
                                entry: (key, value),
                            }),
                        });
                    } else {
                        let mut ov = Overlay::from_delta(base_entries, head);
                        if pos_u32 < base_entries {
                            ov.put_overwrite(pos_u32, Some((key, value)));
                        } else {
                            *ov.added_entries
                                .get_mut((pos_u32 - base_entries) as usize)
                                .unwrap() = Some((key, value));
                        }
                        let base = Arc::clone(base);
                        self.repr = Some(MapRepr::Overlay {
                            base,
                            overlay: Arc::new(ov),
                        });
                    }
                    return Some(old);
                }
                if (head.depth as usize) < DELTA_CAP {
                    let pos_u32 = base_entries + head.added as u32;
                    let added = head.added + 1;
                    let depth = head.depth + 1;
                    let key_hash = hash_value_key(&key);
                    let pos_mask = head.pos_mask | (1u64 << (pos_u32 & 63));
                    let key_mask = head.key_mask | (1u64 << (key_hash & 63));
                    let Some(MapRepr::Delta { base, head: prev }) = self.repr.take() else {
                        unreachable!()
                    };
                    self.repr = Some(MapRepr::Delta {
                        base,
                        head: Arc::new(DeltaNode {
                            prev: Some(prev),
                            pos_mask,
                            key_mask,
                            key_hash,
                            pos: pos_u32,
                            added,
                            depth,
                            entry: (key, value),
                        }),
                    });
                    return None;
                }
                let mut ov = Overlay::from_delta(base_entries, head);
                ov.push_added(key, value);
                let base = Arc::clone(base);
                self.repr = Some(MapRepr::Overlay {
                    base,
                    overlay: Arc::new(ov),
                });
                None
            }
            Some(MapRepr::Overlay { base, overlay }) => {
                if let Some(pos) = base
                    .probe(&key)
                    .0
                    .filter(|&p| !overlay.is_base_tombstoned(p as u32))
                {
                    let old = overlay.entry_at(base, pos).unwrap().1.clone();
                    let ov = Arc::make_mut(overlay);
                    ov.put_overwrite(pos as u32, Some((key, value)));
                    return Some(old);
                }
                let ov = Arc::make_mut(overlay);
                if let Some((idx, _)) = ov.find_added(&key) {
                    let slot = ov.added_entries.get_mut(idx as usize).unwrap().as_mut().unwrap();
                    return Some(std::mem::replace(&mut slot.1, value));
                }
                ov.push_added(key, value);
                None
            }
        }
    }

    fn promote_small_with(&mut self, extra: Entry) {
        let Some(MapRepr::Small(arc)) = self.repr.take() else {
            unreachable!("promote_small_with called on non-small map");
        };
        let large = match Arc::try_unwrap(arc) {
            Ok(small) => small.into_large_with(extra),
            Err(shared) => shared.to_large_with(extra),
        };
        self.repr = Some(MapRepr::Large(Arc::new(large)));
    }

    /// Insert or overwrite using a `(position, slot)` previously returned by
    /// `update_work` on this unmodified map, avoiding a second hash probe.
    pub fn put_probed(&mut self, key: Value, value: Value, position: Option<usize>, slot: usize) {
        match &mut self.repr {
            None => {
                debug_assert!(position.is_none());
                self.repr = Some(MapRepr::Small(Arc::new(SmallOrderedMap::single(key, value))));
            }
            Some(MapRepr::Small(arc)) => {
                if let Some(pos) = position {
                    let small = Arc::make_mut(arc);
                    small.items[pos].as_mut().unwrap().1 = value;
                } else if (arc.len as usize) < SMALL_INLINE_CAP {
                    let small = Arc::make_mut(arc);
                    small.push((key, value));
                } else {
                    self.promote_small_with((key, value));
                }
            }
            Some(MapRepr::Large(arc)) => {
                if let Some(inner) = Arc::get_mut(arc) {
                    inner.put_probed(key, value, position, slot);
                } else if let Some(pos) = position {
                    let mut inner = (**arc).clone();
                    inner.entries.set_cow_discard(pos, (key, value));
                    *arc = Arc::new(inner);
                } else {
                    let base = Arc::clone(arc);
                    let head = DeltaNode::root_insert(base.entries.len() as u32, (key, value));
                    self.repr = Some(MapRepr::Delta {
                        base,
                        head: Arc::new(head),
                    });
                }
            }
            Some(MapRepr::Delta { base, head }) => {
                let base_entries = base.entries.len() as u32;
                if let Some(pos) = position {
                    let pos_u32 = pos as u32;
                    if let Some(delta) = Arc::get_mut(head) {
                        if delta.pos == pos_u32 {
                            delta.entry.1 = value;
                            return;
                        }
                    }
                    if (head.depth as usize) < DELTA_CAP {
                        let depth = head.depth + 1;
                        let added = head.added;
                        let pos_mask = head.pos_mask | (1u64 << (pos_u32 & 63));
                        let key_hash = if pos_u32 >= base_entries { hash_value_key(&key) } else { 0 };
                        let key_mask = head.key_mask;
                        let Some(MapRepr::Delta { base, head: prev }) = self.repr.take() else {
                            unreachable!()
                        };
                        self.repr = Some(MapRepr::Delta {
                            base,
                            head: Arc::new(DeltaNode {
                                prev: Some(prev),
                                pos_mask,
                                key_mask,
                                key_hash,
                                pos: pos_u32,
                                added,
                                depth,
                                entry: (key, value),
                            }),
                        });
                    } else {
                        let mut ov = Overlay::from_delta(base_entries, head);
                        if pos_u32 < base_entries {
                            ov.put_overwrite(pos_u32, Some((key, value)));
                        } else {
                            *ov.added_entries
                                .get_mut((pos_u32 - base_entries) as usize)
                                .unwrap() = Some((key, value));
                        }
                        let base = Arc::clone(base);
                        self.repr = Some(MapRepr::Overlay {
                            base,
                            overlay: Arc::new(ov),
                        });
                    }
                } else if (head.depth as usize) < DELTA_CAP {
                    let pos_u32 = base_entries + head.added as u32;
                    let added = head.added + 1;
                    let depth = head.depth + 1;
                    let key_hash = hash_value_key(&key);
                    let pos_mask = head.pos_mask | (1u64 << (pos_u32 & 63));
                    let key_mask = head.key_mask | (1u64 << (key_hash & 63));
                    let Some(MapRepr::Delta { base, head: prev }) = self.repr.take() else {
                        unreachable!()
                    };
                    self.repr = Some(MapRepr::Delta {
                        base,
                        head: Arc::new(DeltaNode {
                            prev: Some(prev),
                            pos_mask,
                            key_mask,
                            key_hash,
                            pos: pos_u32,
                            added,
                            depth,
                            entry: (key, value),
                        }),
                    });
                } else {
                    let mut ov = Overlay::from_delta(base_entries, head);
                    ov.push_added(key, value);
                    let base = Arc::clone(base);
                    self.repr = Some(MapRepr::Overlay {
                        base,
                        overlay: Arc::new(ov),
                    });
                }
            }
            Some(MapRepr::Overlay { base, overlay }) => {
                let base_entries = base.entries.len();
                let ov = Arc::make_mut(overlay);
                if let Some(pos) = position {
                    if pos < base_entries {
                        ov.put_overwrite(pos as u32, Some((key, value)));
                    } else {
                        *ov.added_entries.get_mut(pos - base_entries).unwrap() = Some((key, value));
                    }
                } else {
                    ov.push_added(key, value);
                }
            }
        }
    }

    pub fn remove(&mut self, key: &Value) -> Option<Value> {
        match &mut self.repr {
            None => None,
            Some(MapRepr::Small(arc)) => {
                let pos = arc.probe(key).0?;
                Arc::make_mut(arc).remove(pos).map(|(_, v)| v)
            }
            Some(MapRepr::Large(arc)) => {
                let (position, slot, _) = arc.probe(key);
                position?;
                Arc::make_mut(arc).remove_probed(position, slot)
            }
            Some(MapRepr::Delta { base, head }) => {
                let (position, slot, _) = base.probe(key);
                if position.is_none() && head.find_added(key, base.entries.len() as u32).is_none() {
                    return None;
                }
                let mut inner = head.materialize(base);
                let removed = if head.added == 0 {
                    inner.remove_probed(position, slot)
                } else {
                    let (p, sl, _) = inner.probe(key);
                    inner.remove_probed(p, sl)
                };
                self.repr = Some(MapRepr::Large(Arc::new(inner)));
                removed
            }
            Some(MapRepr::Overlay { base, overlay }) => {
                if let Some(pos) = base
                    .probe(key)
                    .0
                    .filter(|&p| !overlay.is_base_tombstoned(p as u32))
                {
                    let old = overlay.entry_at(base, pos).unwrap().1.clone();
                    let base_ord = base_ordinal_of(base, pos) as u32;
                    let ov = Arc::make_mut(overlay);
                    ov.put_overwrite(pos as u32, None);
                    insert_sorted_unique(Arc::make_mut(&mut ov.removed_base_ordinals), base_ord);
                    if ov.should_compact(base) {
                        let inner = ov.materialize(base);
                        self.repr = Some(MapRepr::Large(Arc::new(inner)));
                    }
                    return Some(old);
                }
                if let Some((idx, _)) = overlay.find_added(key) {
                    let h = hash_value_key(key);
                    let ov = Arc::make_mut(overlay);
                    let old = ov.added_entries.get_mut(idx as usize).unwrap().take().unwrap().1;
                    ov.remove_added_index(h, idx);
                    insert_sorted_unique(Arc::make_mut(&mut ov.removed_added_indices), idx);
                    if ov.should_compact(base) {
                        let inner = ov.materialize(base);
                        self.repr = Some(MapRepr::Large(Arc::new(inner)));
                    }
                    return Some(old);
                }
                None
            }
        }
    }

    /// Remove using a `(position, slot)` previously returned by `update_work`
    /// on this unmodified map, avoiding a second hash probe.
    pub fn remove_probed(&mut self, position: Option<usize>, slot: usize) -> Option<Value> {
        let pos = position?;
        match &mut self.repr {
            None => None,
            Some(MapRepr::Small(arc)) => Arc::make_mut(arc).remove(pos).map(|(_, v)| v),
            Some(MapRepr::Large(arc)) => Arc::make_mut(arc).remove_probed(Some(pos), slot),
            Some(MapRepr::Delta { base, head }) => {
                let mut inner = head.materialize(base);
                let removed = if head.added == 0 {
                    inner.remove_probed(Some(pos), slot)
                } else {
                    let target_key = if pos < base.entries.len() {
                        head.entry_at(base, pos).unwrap().0.clone()
                    } else {
                        head.find_delta(pos as u32).unwrap().0.clone()
                    };
                    let (p, sl, _) = inner.probe(&target_key);
                    inner.remove_probed(p, sl)
                };
                self.repr = Some(MapRepr::Large(Arc::new(inner)));
                removed
            }
            Some(MapRepr::Overlay { base, overlay }) => {
                let base_entries = base.entries.len();
                if pos < base_entries {
                    if overlay.is_base_tombstoned(pos as u32) {
                        return None;
                    }
                    let old = overlay.entry_at(base, pos)?.1.clone();
                    let base_ord = base_ordinal_of(base, pos) as u32;
                    let ov = Arc::make_mut(overlay);
                    ov.put_overwrite(pos as u32, None);
                    insert_sorted_unique(Arc::make_mut(&mut ov.removed_base_ordinals), base_ord);
                    if ov.should_compact(base) {
                        let inner = ov.materialize(base);
                        self.repr = Some(MapRepr::Large(Arc::new(inner)));
                    }
                    return Some(old);
                }
                let idx = (pos - base_entries) as u32;
                let key = overlay.added_entries.get(idx as usize)?.as_ref()?.0.clone();
                let h = hash_value_key(&key);
                let ov = Arc::make_mut(overlay);
                let old = ov.added_entries.get_mut(idx as usize)?.take()?.1;
                ov.remove_added_index(h, idx);
                insert_sorted_unique(Arc::make_mut(&mut ov.removed_added_indices), idx);
                if ov.should_compact(base) {
                    let inner = ov.materialize(base);
                    self.repr = Some(MapRepr::Large(Arc::new(inner)));
                }
                Some(old)
            }
        }
    }
}

#[inline(always)]
fn keys_eq_fast(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::U64(x), Value::U64(y)) => x == y,
        (Value::I64(x), Value::I64(y)) => x == y,
        (Value::Atom(x), Value::Atom(y)) => x == y,
        (Value::Bool(x), Value::Bool(y)) => x == y,
        (Value::Text(x), Value::Text(y)) => x == y,
        _ => a == b,
    }
}

impl OrderedMapInner {
    #[inline]
    fn put_probed(&mut self, key: Value, value: Value, position: Option<usize>, slot: usize) {
        if let Some(position) = position {
            self.entries.set_value_discard_in_place(position, value);
            return;
        }
        let _ = self.put_probed_returning_old(key, value, None, slot);
    }

    fn put_probed_returning_old(
        &mut self,
        key: Value,
        value: Value,
        position: Option<usize>,
        mut slot: usize,
    ) -> Option<Value> {
        if let Some(position) = position {
            return Some(self.entries.set_value_in_place(position, value));
        }
        if self.index.as_ref().is_some_and(|index| self.entries.len() * 2 >= index.slots.len()) {
            self.rebuild();
            slot = self.probe(&key).1;
        }
        let position = self.entries.len();
        self.entries.push(Some((key, value)));
        if let Some(index) = &mut self.index {
            let idx = Arc::make_mut(index);
            idx.slots[slot] = position as u32 + 1;
            idx.append();
        } else if self.entries.len() > SMALL_MAP_LIMIT {
            self.rebuild();
        }
        None
    }

    fn remove_probed(&mut self, position: Option<usize>, slot: usize) -> Option<Value> {
        let position = position?;
        let removed = if let Some(index) = &mut self.index {
            let idx = Arc::make_mut(index);
            idx.slots[slot] = DELETED;
            idx.remove(position);
            self.entries.get_mut(position).unwrap().take()
        } else {
            self.entries.remove_small(position)
        };
        if self.index.is_some() && self.index.as_ref().unwrap().len * 2 <= self.entries.len() {
            self.rebuild();
        }
        removed.map(|(_, value)| value)
    }

    #[inline]
    fn get_value(&self, key: &Value) -> Option<&Value> {
        let Some(index) = &self.index else {
            let EntryNode::Leaf(leaf) = &self.entries.root else {
                unreachable!("unindexed small map is always a single leaf");
            };
            for item in leaf.as_slice() {
                if let Some((candidate, val)) = item.as_ref() {
                    if keys_eq_fast(candidate, key) {
                        return Some(val);
                    }
                }
            }
            return None;
        };
        let mask = index.slots.len() - 1;
        let mut slot = hash_fast(key)? as usize & mask;
        for _ in 0..index.slots.len() {
            match index.slots[slot] {
                EMPTY => return None,
                DELETED => {}
                entry => {
                    let position = entry as usize - 1;
                    if let Some(Some((candidate, val))) = self.entries.get(position) {
                        if keys_eq_fast(candidate, key) {
                            return Some(val);
                        }
                    }
                }
            }
            slot = (slot + 1) & mask;
        }
        None
    }

    #[inline]
    fn get_text_value(&self, key: &str) -> Option<&Value> {
        let Some(index) = &self.index else {
            let EntryNode::Leaf(leaf) = &self.entries.root else {
                unreachable!("unindexed small map is always a single leaf");
            };
            for item in leaf.as_slice() {
                if let Some((Value::Text(t), val)) = item.as_ref() {
                    if t == key {
                        return Some(val);
                    }
                }
            }
            return None;
        };
        let mask = index.slots.len() - 1;
        let mut slot = hash_map_key(crate::sum_layout::MapKey::Text(key)) as usize & mask;
        for _ in 0..index.slots.len() {
            match index.slots[slot] {
                EMPTY => return None,
                DELETED => {}
                entry => {
                    let position = entry as usize - 1;
                    if let Some(Some((Value::Text(t), val))) = self.entries.get(position) {
                        if t == key {
                            return Some(val);
                        }
                    }
                }
            }
            slot = (slot + 1) & mask;
        }
        None
    }

    /// Return a matching position, the matching or reusable hash slot,
    /// and the number of slots visited.
    #[inline]
    fn probe(&self, key: &Value) -> (Option<usize>, usize, usize) {
        let Some(index) = &self.index else {
            let EntryNode::Leaf(leaf) = &self.entries.root else {
                unreachable!("unindexed small map is always a single leaf");
            };
            let items = leaf.as_slice();
            for (idx, item) in items.iter().enumerate() {
                if let Some((candidate, _)) = item.as_ref() {
                    if keys_eq_fast(candidate, key) {
                        return (Some(idx), 0, idx + 1);
                    }
                }
            }
            return (None, 0, items.len());
        };
        let mask = index.slots.len() - 1;
        let mut slot = hash(key) as usize & mask;
        let mut deleted = None;
        for probes in 1..=index.slots.len() {
            match index.slots[slot] {
                EMPTY => return (None, deleted.unwrap_or(slot), probes),
                DELETED => {
                    deleted.get_or_insert(slot);
                }
                entry => {
                    let position = entry as usize - 1;
                    if let Some(Some((candidate, _))) = self.entries.get(position) {
                        if keys_eq_fast(candidate, key) {
                            return (Some(position), slot, probes);
                        }
                    }
                }
            }
            slot = (slot + 1) & mask;
        }
        unreachable!("map index has an empty slot")
    }

    fn probe_text(&self, key: &str) -> Option<usize> {
        let Some(index) = &self.index else {
            let EntryNode::Leaf(leaf) = &self.entries.root else {
                unreachable!("unindexed small map is always a single leaf");
            };
            return leaf
                .as_slice()
                .iter()
                .filter_map(Option::as_ref)
                .position(|(candidate, _)| matches!(candidate, Value::Text(t) if t == key));
        };
        let mask = index.slots.len() - 1;
        let mut slot = hash_map_key(crate::sum_layout::MapKey::Text(key)) as usize & mask;
        for _ in 0..index.slots.len() {
            match index.slots[slot] {
                EMPTY => return None,
                DELETED => {}
                entry => {
                    let position = entry as usize - 1;
                    if matches!(&self.entries.get(position).unwrap().as_ref().unwrap().0, Value::Text(t) if t == key) {
                        return Some(position);
                    }
                }
            }
            slot = (slot + 1) & mask;
        }
        None
    }

    fn rebuild(&mut self) {
        let compacted = self.entries.compact_from();
        let len = compacted.len();
        self.entries = EntryTree::from_entries(compacted);
        if len <= SMALL_MAP_LIMIT {
            self.index = None;
            return;
        }
        let mut slots = vec![EMPTY; (len * 4).next_power_of_two()];
        let mask = slots.len() - 1;
        for position in 0..len {
            let (key, _) = self.entries.get(position).unwrap().as_ref().unwrap();
            let mut slot = hash(key) as usize & mask;
            while slots[slot] != EMPTY {
                slot = (slot + 1) & mask;
            }
            slots[slot] = position as u32 + 1;
        }
        let order = (1..=len).map(|position| low_bit(position) as u32).collect();
        self.index = Some(Arc::new(Index { slots, order, len }));
    }
}

impl Index {
    fn prefix(&self, mut end: usize) -> u32 {
        let mut total = 0;
        while end != 0 {
            total += self.order[end - 1];
            end -= low_bit(end);
        }
        total
    }

    fn append(&mut self) {
        let end = self.order.len() + 1;
        let prior = self.prefix(end - 1) - self.prefix(end - low_bit(end));
        self.order.push(prior + 1);
        self.len += 1;
    }

    fn remove(&mut self, position: usize) {
        let mut end = position + 1;
        while let Some(count) = self.order.get_mut(end - 1) {
            *count -= 1;
            end += low_bit(end);
        }
        self.len -= 1;
    }

    fn position(&self, ordinal: usize) -> usize {
        let mut within = ordinal as u32;
        let mut prefix = 0;
        let mut step = self.order.len().next_power_of_two();
        while step != 0 {
            let end = prefix + step;
            if let Some(&count) = self.order.get(end - 1) {
                if count <= within {
                    within -= count;
                    prefix = end;
                }
            }
            step /= 2;
        }
        prefix
    }
}

fn low_bit(position: usize) -> usize {
    position.isolate_lowest_one()
}

#[inline]
fn hash_seed() -> u64 {
    static SEED: AtomicU64 = AtomicU64::new(0);
    let s = SEED.load(Ordering::Relaxed);
    if s != 0 {
        return s;
    }
    let init = RandomState::new().hash_one(0x9e3779b97f4a7c15u64) | 1;
    match SEED.compare_exchange(0, init, Ordering::Relaxed, Ordering::Relaxed) {
        Ok(_) => init,
        Err(existing) => existing,
    }
}

#[inline]
fn mix64(mut x: u64) -> u64 {
    x ^= x >> 30;
    x = x.wrapping_mul(0xbf58476d1ce4e5b9);
    x ^= x >> 27;
    x = x.wrapping_mul(0x94d049bb133111eb);
    x ^ (x >> 31)
}

#[inline]
fn hash_map_key(key: crate::sum_layout::MapKey<'_>) -> u64 {
    use crate::sum_layout::MapKey;
    let seed = hash_seed();
    match key {
        MapKey::U64(n) => mix64(n ^ seed),
        MapKey::I64(n) => mix64((n as u64) ^ seed.wrapping_mul(0x9e3779b97f4a7c15)),
        MapKey::Bool(b) => mix64((b as u64) ^ seed.wrapping_mul(0x517cc1b727220a95)),
        MapKey::Atom(id) => mix64(id.raw() ^ seed.wrapping_mul(0x2545f4914f6cdd1d)),
        MapKey::Text(s) => {
            let bytes = s.as_bytes();
            let mut h = seed ^ (bytes.len() as u64).wrapping_mul(0x9e3779b97f4a7c15);
            let (chunks, rem) = bytes.as_chunks::<8>();
            for &chunk in chunks {
                let word = u64::from_ne_bytes(chunk);
                h = h.rotate_left(5).bitxor_mul(word);
            }
            if !rem.is_empty() {
                let mut tail = 0u64;
                for (i, &b) in rem.iter().enumerate() {
                    tail |= (b as u64) << (i * 8);
                }
                h = h.rotate_left(5).bitxor_mul(tail);
            }
            mix64(h)
        }
        MapKey::Record(fields) => {
            let mut h = seed ^ (fields.len() as u64).wrapping_mul(0x9e3779b97f4a7c15);
            for field in fields {
                h = h.rotate_left(7).bitxor_mul(hash_map_key(field));
            }
            mix64(h)
        }
    }
}

trait HashMixExt {
    fn bitxor_mul(self, word: u64) -> u64;
}

impl HashMixExt for u64 {
    #[inline]
    fn bitxor_mul(self, word: u64) -> u64 {
        (self ^ word).wrapping_mul(0x517cc1b727220a95)
    }
}

#[inline(always)]
fn hash_fast(key: &Value) -> Option<u64> {
    let seed = hash_seed();
    match key {
        Value::U64(n) => Some(mix64(*n ^ seed)),
        Value::I64(n) => Some(mix64((*n as u64) ^ seed.wrapping_mul(0x9e3779b97f4a7c15))),
        Value::Bool(b) => Some(mix64((*b as u64) ^ seed.wrapping_mul(0x517cc1b727220a95))),
        Value::Atom(id) => Some(mix64(id.raw() ^ seed.wrapping_mul(0x2545f4914f6cdd1d))),
        Value::Text(s) => Some(hash_map_key(crate::sum_layout::MapKey::Text(s))),
        _ => map_key(key).ok().map(hash_map_key),
    }
}

#[inline(always)]
fn hash(key: &Value) -> u64 {
    hash_fast(key).expect("indexed Map key has been validated")
}

impl FromIterator<Entry> for OrderedMap {
    fn from_iter<T: IntoIterator<Item = Entry>>(entries: T) -> Self {
        // Decoders validate duplicates and types after constructing the
        // logical value. Keep malformed entries available for that check.
        let collected: Vec<Entry> = entries.into_iter().collect();
        if collected.is_empty() {
            return Self { repr: None };
        }
        if collected.len() <= SMALL_INLINE_CAP {
            return Self {
                repr: Some(MapRepr::Small(Arc::new(SmallOrderedMap::from_vec(
                    collected, false,
                )))),
            };
        }
        let can_index = collected.len() > SMALL_MAP_LIMIT
            && collected.iter().all(|(key, _)| map_key(key).is_ok());
        let mut inner = OrderedMapInner {
            entries: EntryTree::from_entries(collected),
            index: None,
            unique_keys: false,
        };
        if can_index {
            inner.rebuild();
        }
        Self {
            repr: Some(MapRepr::Large(Arc::new(inner))),
        }
    }
}

impl OrderedMap {
    /// Construct an `OrderedMap` directly from an iterator of already-unique entries,
    /// avoiding any intermediate `Vec` allocation for small maps (`<= SMALL_INLINE_CAP`).
    pub fn try_from_unique_iter<I>(len_hint: usize, iter: I) -> Option<Self>
    where
        I: IntoIterator<Item = Option<Entry>>,
    {
        if len_hint == 0 {
            let mut it = iter.into_iter();
            if it.next().is_none() {
                return Some(Self { repr: None });
            }
            return None;
        }
        if len_hint <= SMALL_INLINE_CAP {
            let mut items: [Option<Entry>; SMALL_INLINE_CAP] = [None, None, None, None];
            let mut len = 0usize;
            let mut it = iter.into_iter();
            while let Some(item) = it.next() {
                let entry = item?;
                if len < SMALL_INLINE_CAP {
                    items[len] = Some(entry);
                    len += 1;
                } else {
                    let mut collected = Vec::with_capacity(len_hint.max(len + 1));
                    for slot in &mut items {
                        if let Some(e) = slot.take() {
                            collected.push(e);
                        }
                    }
                    collected.push(entry);
                    for rest in it {
                        collected.push(rest?);
                    }
                    return Some(Self::from(collected));
                }
            }
            if len == 0 {
                return Some(Self { repr: None });
            }
            return Some(Self {
                repr: Some(MapRepr::Small(Arc::new(SmallOrderedMap {
                    len: len as u8,
                    unique_keys: true,
                    items,
                }))),
            });
        }
        let mut collected = Vec::with_capacity(len_hint);
        for item in iter {
            collected.push(item?);
        }
        Some(Self::from(collected))
    }
}

impl From<Vec<Entry>> for OrderedMap {
    fn from(entries: Vec<Entry>) -> Self {
        entries.into_iter().collect()
    }
}

impl PartialEq for OrderedMap {
    fn eq(&self, other: &Self) -> bool {
        match (&self.repr, &other.repr) {
            (None, None) => true,
            (Some(MapRepr::Small(a)), Some(MapRepr::Small(b))) if Arc::ptr_eq(a, b) => true,
            (Some(MapRepr::Large(a)), Some(MapRepr::Large(b))) if Arc::ptr_eq(a, b) => true,
            (Some(MapRepr::Delta { head: a, .. }), Some(MapRepr::Delta { head: b, .. })) if Arc::ptr_eq(a, b) => true,
            (
                Some(MapRepr::Overlay { base: ba, overlay: oa }),
                Some(MapRepr::Overlay { base: bb, overlay: ob }),
            ) if Arc::ptr_eq(ba, bb) && Arc::ptr_eq(oa, ob) => true,
            _ => self.len() == other.len() && self.iter().eq(other.iter()),
        }
    }
}

impl Eq for OrderedMap {}

impl std::fmt::Debug for OrderedMap {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_list().entries(self).finish()
    }
}

enum IterOverlay<'a> {
    None,
    Delta {
        head: &'a DeltaNode,
        added_end: u32,
    },
    Overlay {
        overwrites: Option<&'a PosBranch>,
        added_root: Option<&'a EntryNode>,
    },
}

pub struct MapIter<'a> {
    stack: [(&'a [Option<EntryNode>], usize); 12],
    depth: u8,
    leaf: &'a [Option<Entry>],
    leaf_idx: usize,
    pos: u32,
    overlay: IterOverlay<'a>,
}

impl<'a> MapIter<'a> {
    #[inline]
    fn empty() -> Self {
        Self {
            stack: [(&[], 0); 12],
            depth: 0,
            leaf: &[],
            leaf_idx: 0,
            pos: 0,
            overlay: IterOverlay::None,
        }
    }

    #[inline]
    fn from_root(mut node: &'a EntryNode, overlay: IterOverlay<'a>) -> Self {
        let mut stack: [(&'a [Option<EntryNode>], usize); 12] = [(&[], 0); 12];
        let mut depth = 0u8;
        loop {
            match node {
                EntryNode::Leaf(leaf) => {
                    return Self {
                        stack,
                        depth,
                        leaf: leaf.as_slice(),
                        leaf_idx: 0,
                        pos: 0,
                        overlay,
                    };
                }
                EntryNode::Branch(branch) => {
                    let children = branch.as_slice();
                    if children.is_empty() {
                        return Self::empty();
                    }
                    stack[depth as usize] = (children, 1);
                    depth += 1;
                    node = children[0].as_ref().unwrap();
                }
            }
        }
    }
}

impl<'a> Iterator for MapIter<'a> {
    type Item = &'a Entry;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        loop {
            while self.leaf_idx < self.leaf.len() {
                let item = &self.leaf[self.leaf_idx];
                let cur_pos = self.pos;
                self.leaf_idx += 1;
                self.pos += 1;
                match &self.overlay {
                    IterOverlay::None => {}
                    IterOverlay::Delta { head, .. } => {
                        if let Some(entry) = head.find_delta(cur_pos) {
                            return Some(entry);
                        }
                    }
                    IterOverlay::Overlay { overwrites, .. } => {
                        if let Some(ov) = overwrites {
                            match ov.get(cur_pos, 0) {
                                Some(Some(entry)) => return Some(entry),
                                Some(None) => continue,
                                None => {}
                            }
                        }
                    }
                }
                if let Some(entry) = item.as_ref() {
                    return Some(entry);
                }
            }
            let next_node = loop {
                if self.depth == 0 {
                    match &mut self.overlay {
                        IterOverlay::Delta { head, added_end } => {
                            if self.pos < *added_end {
                                let p = self.pos;
                                self.pos += 1;
                                return head.find_delta(p);
                            }
                            return None;
                        }
                        IterOverlay::Overlay {
                            overwrites,
                            added_root,
                        } => {
                            if let Some(root) = added_root.take() {
                                *overwrites = None;
                                break root;
                            }
                            return None;
                        }
                        IterOverlay::None => return None,
                    }
                }
                let top = (self.depth - 1) as usize;
                let (children, idx) = &mut self.stack[top];
                if *idx < children.len() {
                    let child = children[*idx].as_ref().unwrap();
                    *idx += 1;
                    break child;
                }
                self.depth -= 1;
            };
            let mut node = next_node;
            loop {
                match node {
                    EntryNode::Leaf(leaf) => {
                        self.leaf = leaf.as_slice();
                        self.leaf_idx = 0;
                        break;
                    }
                    EntryNode::Branch(branch) => {
                        let children = branch.as_slice();
                        if children.is_empty() {
                            self.leaf = &[];
                            self.leaf_idx = 0;
                            break;
                        }
                        self.stack[self.depth as usize] = (children, 1);
                        self.depth += 1;
                        node = children[0].as_ref().unwrap();
                    }
                }
            }
        }
    }
}

impl<'a> IntoIterator for &'a OrderedMap {
    type Item = &'a Entry;
    type IntoIter = MapIter<'a>;

    fn into_iter(self) -> Self::IntoIter {
        match self.repr.as_ref() {
            Some(MapRepr::Small(small)) if small.len > 0 => MapIter {
                stack: [(&[], 0); 12],
                depth: 0,
                leaf: small.as_slice(),
                leaf_idx: 0,
                pos: 0,
                overlay: IterOverlay::None,
            },
            Some(MapRepr::Large(inner)) if !inner.entries.is_empty() => {
                MapIter::from_root(&inner.entries.root, IterOverlay::None)
            }
            Some(MapRepr::Delta { base, head }) if !base.entries.is_empty() => {
                let added_end = base.entries.len() as u32 + head.added as u32;
                MapIter::from_root(
                    &base.entries.root,
                    IterOverlay::Delta { head, added_end },
                )
            }
            Some(MapRepr::Overlay { base, overlay }) if !base.entries.is_empty() => {
                let added_root = (!overlay.added_entries.is_empty())
                    .then_some(&overlay.added_entries.root);
                MapIter::from_root(
                    &base.entries.root,
                    IterOverlay::Overlay {
                        overwrites: overlay.overwrites.as_deref(),
                        added_root,
                    },
                )
            }
            _ => MapIter::empty(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sum_layout::ValueShape;
    use crate::value_wire;
    use celc_parser::Type;

    #[test]
    fn updates_and_order_match_a_linear_map_through_growth_and_compaction() {
        let mut map = OrderedMap::default();
        let mut expected = Vec::new();
        let mut seed = 37u64;
        for step in 0..4096 {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            let key = Value::U64((seed >> 32) % 101);
            let position = expected.iter().position(|(candidate, _)| candidate == &key);
            if step % 173 < 100 {
                let value = Value::U64(step);
                map.put(key.clone(), value.clone());
                if let Some(position) = position {
                    expected[position].1 = value;
                } else {
                    expected.push((key.clone(), value));
                }
            } else {
                assert_eq!(map.remove(&key), position.map(|position| expected.remove(position).1));
            }
            assert!(map.iter().eq(expected.iter()));
            for (ordinal, entry) in expected.iter().enumerate() {
                assert_eq!(map.at(ordinal), Some(entry));
                assert_eq!(map.get(&entry.0), Some(&entry.1));
            }
            assert_eq!(map.at(expected.len()), None);
        }
    }

    #[test]
    fn wire_payload_is_identical_for_indexed_and_dense_entry_order() {
        let shape = ValueShape::parse(&Type {
            name: "Map".into(),
            arguments: ["u64", "String"].map(|name| Type { name: name.into(), arguments: vec![] }).into(),
        }).unwrap();
        let mut map = OrderedMap::default();
        for key in 0..48 {
            map.put(Value::U64(key), Value::Text(format!("value-{key}")));
        }
        for key in (0..32).step_by(2) {
            map.remove(&Value::U64(key));
        }
        let dense: OrderedMap = map.iter().cloned().collect();
        assert!(map.inner_ref().unwrap().index.is_some());
        let logical = Value::Map(map);
        let encoded = value_wire::encode(&shape, &logical).unwrap();
        assert_eq!(encoded, value_wire::encode(&shape, &Value::Map(dense)).unwrap());
        assert_eq!(value_wire::decode(&shape, &encoded).unwrap(), logical);
    }

    #[test]
    fn cow_clone_is_isolated_and_reuses_unique_storage() {
        let mut map = OrderedMap::default();
        assert!(map.is_unique());
        for key in 0..32u64 {
            map.put(Value::U64(key), Value::U64(key));
        }
        assert!(map.is_unique());
        let ptr_before = map.inner_ref().unwrap() as *const OrderedMapInner;
        map.put(Value::U64(0), Value::U64(999));
        assert_eq!(map.inner_ref().unwrap() as *const OrderedMapInner, ptr_before);

        let snapshot = map.clone();
        assert!(!map.is_unique());
        assert!(!snapshot.is_unique());
        assert_eq!(
            map.inner_ref().unwrap() as *const OrderedMapInner,
            snapshot.inner_ref().unwrap() as *const OrderedMapInner
        );

        map.put(Value::U64(1), Value::U64(777));
        assert!(map.is_unique());
        assert_eq!(map.get(&Value::U64(1)), Some(&Value::U64(777)));
        assert_eq!(snapshot.get(&Value::U64(1)), Some(&Value::U64(1)));
        drop(map);
        assert!(snapshot.is_unique());
    }

    #[test]
    fn delta_buffer_overwrites_flush_and_isolation_across_retained_snapshots() {
        let mut map = OrderedMap::default();
        let mut ref_entries: Vec<(Value, Value)> = Vec::new();
        for k in 0..64u64 {
            map.put(Value::U64(k), Value::U64(k));
            ref_entries.push((Value::U64(k), Value::U64(k)));
        }

        let mut snapshots: Vec<(OrderedMap, Vec<(Value, Value)>)> = Vec::new();
        // Perform 14 retained existing-key overwrites (including repeat overwrites of the same key
        // and crossing DELTA_CAP = 8 to exercise delta flush).
        let updates: &[(u64, u64)] = &[
            (5, 1005),
            (10, 1010),
            (5, 2005),
            (15, 1015),
            (20, 1020),
            (25, 1025),
            (30, 1030),
            (35, 1035),
            (40, 1040),
            (45, 1045), // crosses DELTA_CAP -> triggers flush
            (50, 1050),
            (5, 3005),
            (63, 1063),
            (0, 1000),
        ];

        for &(k, v) in updates {
            snapshots.push((map.clone(), ref_entries.clone()));
            map.put(Value::U64(k), Value::U64(v));
            ref_entries[k as usize].1 = Value::U64(v);
        }
        snapshots.push((map.clone(), ref_entries.clone()));

        for (snap, expected) in &snapshots {
            assert_eq!(snap.len(), expected.len());
            let iter_vec: Vec<(Value, Value)> = snap.iter().cloned().collect();
            assert_eq!(&iter_vec, expected);
            for (idx, (k, v)) in expected.iter().enumerate() {
                assert_eq!(snap.get(k), Some(v));
                assert_eq!(snap.at(idx), Some(&(k.clone(), v.clone())));
            }
            let dense: OrderedMap = expected.iter().cloned().collect();
            assert_eq!(snap, &dense);
        }

        // Verify remove after buffered deltas preserves remaining entries.
        let mut after_remove = snapshots[4].0.clone();
        assert_eq!(after_remove.remove(&Value::U64(5)), Some(Value::U64(2005)));
        assert_eq!(after_remove.get(&Value::U64(5)), None);
        assert_eq!(after_remove.len(), 63);
        assert_eq!(snapshots[4].0.get(&Value::U64(5)), Some(&Value::U64(2005)));
    }
    #[test]
    fn shared_large_map_new_key_put_uses_delta_without_cloning_base() {
        let mut base = OrderedMap::default();
        let mut expected = Vec::new();
        for i in 0..512u64 {
            let k = Value::U64(i);
            let v = Value::U64(i * 10);
            base.put(k.clone(), v.clone());
            expected.push((k, v));
        }
        let base_ptr = base.inner_ref().unwrap() as *const OrderedMapInner;
        let mut forked = base.clone();
        for i in 512..524u64 {
            let k = Value::U64(i);
            let v = Value::U64(i * 100);
            forked.put(k.clone(), v.clone());
            expected.push((k, v));
            assert_eq!(forked.inner_ref().unwrap() as *const OrderedMapInner, base_ptr);
        }
        forked.put(Value::U64(515), Value::U64(999_999));
        expected[515].1 = Value::U64(999_999);
        forked.put(Value::U64(10), Value::U64(777_777));
        expected[10].1 = Value::U64(777_777);
        assert_eq!(forked.inner_ref().unwrap() as *const OrderedMapInner, base_ptr);

        assert_eq!(forked.len(), expected.len());
        assert_eq!(base.len(), 512);
        assert_eq!(base.get(&Value::U64(515)), None);
        assert_eq!(base.get(&Value::U64(10)), Some(&Value::U64(100)));
        assert!(forked.iter().eq(expected.iter()));
        for (ord, (k, v)) in expected.iter().enumerate() {
            assert_eq!(forked.get(k), Some(v));
            assert_eq!(forked.at(ord), Some(&(k.clone(), v.clone())));
        }
        assert_eq!(forked.remove(&Value::U64(515)), Some(Value::U64(999_999)));
        expected.remove(515);
        assert!(forked.iter().eq(expected.iter()));
    }

    #[test]
    fn persistent_overlay_scales_past_delta_cap_without_cloning_base() {
        let mut base = OrderedMap::default();
        let mut expected = Vec::new();
        for i in 0..1024u64 {
            let k = Value::Text(format!("k{i}"));
            let v = Value::U64(i);
            base.put(k.clone(), v.clone());
            expected.push((k, v));
        }
        let base_ptr = base.inner_ref().unwrap() as *const OrderedMapInner;
        let mut forked = base.clone();
        let mut snapshots: Vec<(OrderedMap, Vec<Entry>)> = Vec::new();

        // Cross DELTA_CAP (32) cleanly up to 200 new keys + base/added overwrites.
        for i in 0..200u64 {
            let k = Value::Text(format!("new_{i}"));
            let v = Value::U64(10_000 + i);
            forked.put(k.clone(), v.clone());
            expected.push((k, v));
            assert_eq!(
                forked.inner_ref().unwrap() as *const OrderedMapInner,
                base_ptr,
                "overlay must not clone base at insert {i}"
            );
            if i == 31 || i == 32 || i == 64 || i == 150 {
                // Overwrite a base key and an already-added key.
                let bk = Value::Text(format!("k{}", i * 3));
                let bv = Value::U64(900_000 + i);
                assert_eq!(
                    forked.put_returning_old(bk.clone(), bv.clone()),
                    Some(expected[(i * 3) as usize].1.clone())
                );
                expected[(i * 3) as usize].1 = bv;

                let ak = Value::Text(format!("new_{}", i / 2));
                let av = Value::U64(800_000 + i);
                let old_pos = 1024 + (i / 2) as usize;
                assert_eq!(
                    forked.put_returning_old(ak.clone(), av.clone()),
                    Some(expected[old_pos].1.clone())
                );
                expected[old_pos].1 = av;

                snapshots.push((forked.clone(), expected.clone()));
            }
        }
        assert!(matches!(forked.repr, Some(MapRepr::Overlay { .. })));
        snapshots.push((forked.clone(), expected.clone()));

        // Verify base is untouched and every snapshot (including forked Overlays) is exact.
        assert_eq!(base.len(), 1024);
        assert_eq!(base.get_text("new_0"), None);
        assert_eq!(base.get_text("k96"), Some(&Value::U64(96)));

        for (snap, exp) in &snapshots {
            assert_eq!(snap.len(), exp.len());
            assert!(snap.iter().eq(exp.iter()));
            for (ord, (k, v)) in exp.iter().enumerate() {
                assert_eq!(snap.at(ord), Some(&(k.clone(), v.clone())));
                assert_eq!(snap.get(k), Some(v));
                if let Value::Text(t) = k {
                    assert_eq!(snap.get_text(t), Some(v));
                }
            }
            let dense: OrderedMap = exp.iter().cloned().collect();
            assert_eq!(snap, &dense);
        }

        // Remove both a base key and an overlay-added key while keeping snapshot isolated.
        let snap_before_remove = forked.clone();
        assert_eq!(
            forked.remove(&Value::Text("new_100".into())),
            Some(Value::U64(10_100))
        );
        assert_eq!(
            forked.remove(&Value::Text("k96".into())),
            Some(Value::U64(900_032))
        );
        assert_eq!(forked.len(), expected.len() - 2);
        assert_eq!(snap_before_remove.len(), expected.len());
        assert_eq!(snap_before_remove.get_text("new_100"), Some(&Value::U64(10_100)));
        assert_eq!(snap_before_remove.get_text("k96"), Some(&Value::U64(900_032)));
    }

    #[test]
    fn hash_hamt_handles_identical_hash_collisions() {
        let mut entries = EntryTree::default();
        entries.push(Some((Value::U64(1), Value::U64(10))));
        entries.push(Some((Value::U64(2), Value::U64(20))));
        entries.push(Some((Value::U64(3), Value::U64(30))));
        let mut root = Arc::new(HashBranch {
            bitmap: 0,
            children: Vec::new(),
        });
        HashBranch::insert(&mut root, 0xdead_beef_cafe_babe, 0, 0);
        HashBranch::insert(&mut root, 0xdead_beef_cafe_babe, 1, 0);
        HashBranch::insert(&mut root, 0xdead_beef_cafe_0000, 2, 0);
        assert_eq!(
            root.get(0xdead_beef_cafe_babe, 0, &entries, |k| *k == Value::U64(1))
                .map(|(i, _)| i),
            Some(0)
        );
        assert_eq!(
            root.get(0xdead_beef_cafe_babe, 0, &entries, |k| *k == Value::U64(2))
                .map(|(i, _)| i),
            Some(1)
        );
        assert_eq!(
            root.get(0xdead_beef_cafe_0000, 0, &entries, |k| *k == Value::U64(3))
                .map(|(i, _)| i),
            Some(2)
        );
        assert!(root
            .get(0xdead_beef_cafe_babe, 0, &entries, |k| *k == Value::U64(99))
            .is_none());
    }

    #[test]
    fn persistent_overlay_large_scale_mixed_workload() {
        let mut base = OrderedMap::default();
        let mut expected: Vec<Entry> = Vec::with_capacity(2600);
        for i in 0..2000u64 {
            let k = Value::Text(format!("k{i}"));
            let v = Value::U64(i);
            base.put(k.clone(), v.clone());
            expected.push((k, v));
        }
        let base_ptr = base.inner_ref().unwrap() as *const OrderedMapInner;
        let mut cur = base.clone();

        // 500 new inserts + 200 interleaved overwrites (base & added) -> stays in Overlay, never clones base.
        for i in 0..500u64 {
            let k = Value::Text(format!("new_{i}"));
            let v = Value::U64(100_000 + i);
            cur.put(k.clone(), v.clone());
            expected.push((k, v));
            if i % 5 == 0 {
                let bi = (i * 3) as usize;
                let bk = Value::Text(format!("k{bi}"));
                let bv = Value::U64(500_000 + i);
                cur.put(bk, bv.clone());
                expected[bi].1 = bv;
            }
            if i > 10 && i % 5 == 2 {
                let ai = (i / 2) as usize;
                let ak = Value::Text(format!("new_{ai}"));
                let av = Value::U64(700_000 + i);
                cur.put(ak, av.clone());
                expected[2000 + ai].1 = av;
            }
            assert_eq!(cur.inner_ref().unwrap() as *const OrderedMapInner, base_ptr);
        }
        assert!(matches!(cur.repr, Some(MapRepr::Overlay { .. })));

        // Snapshot before removes must stay completely isolated.
        let snap_overlay = cur.clone();
        let snap_expected = expected.clone();

        // Remove 50 base keys + 50 added keys.
        for i in 0..50u64 {
            let bk = Value::Text(format!("k{}", i * 17));
            let pos = expected.iter().position(|(k, _)| k == &bk).unwrap();
            assert_eq!(cur.remove(&bk), Some(expected.remove(pos).1));

            let ak = Value::Text(format!("new_{}", i * 7));
            let pos = expected.iter().position(|(k, _)| k == &ak).unwrap();
            assert_eq!(cur.remove(&ak), Some(expected.remove(pos).1));
        }

        assert_eq!(cur.len(), expected.len());
        assert!(cur.iter().eq(expected.iter()));
        for (ord, (k, v)) in expected.iter().enumerate() {
            assert_eq!(cur.at(ord), Some(&(k.clone(), v.clone())));
            assert_eq!(cur.get(k), Some(v));
        }

        // Removing 100 keys on Overlay must NOT clone base!
        assert_eq!(cur.inner_ref().unwrap() as *const OrderedMapInner, base_ptr);
        assert!(matches!(cur.repr, Some(MapRepr::Overlay { .. })));

        // Re-inserting a deleted base key must append at the END of insertion order.
        let reinserted_key = Value::Text("k0".into());
        let reinserted_val = Value::U64(9_999_999);
        assert_eq!(cur.get(&reinserted_key), None);
        assert_eq!(cur.put_returning_old(reinserted_key.clone(), reinserted_val.clone()), None);
        expected.push((reinserted_key.clone(), reinserted_val.clone()));
        assert_eq!(cur.len(), expected.len());
        assert_eq!(cur.get(&reinserted_key), Some(&reinserted_val));
        assert_eq!(cur.at(expected.len() - 1), Some(&(reinserted_key, reinserted_val)));
        assert!(cur.iter().eq(expected.iter()));
        assert_eq!(cur.inner_ref().unwrap() as *const OrderedMapInner, base_ptr);

        // Verify both base and retained Overlay snapshot are untouched.
        assert_eq!(base.len(), 2000);
        assert_eq!(base.get_text("k0"), Some(&Value::U64(0)));
        assert_eq!(snap_overlay.len(), snap_expected.len());
        assert!(snap_overlay.iter().eq(snap_expected.iter()));
    }

    #[test]
    fn persistent_overlay_tombstone_compaction_and_reinsert_remove_cycles() {
        let mut base = OrderedMap::default();
        let mut expected = Vec::with_capacity(6000);
        for i in 0..6000u64 {
            let k = Value::Text(format!("b_{i}"));
            let v = Value::U64(i);
            base.put(k.clone(), v.clone());
            expected.push((k, v));
        }
        let base_ptr = base.inner_ref().unwrap() as *const OrderedMapInner;
        let mut cur = base.clone();
        // Promote to Overlay via > DELTA_CAP new keys.
        for i in 0..200u64 {
            let k = Value::Text(format!("a_{i}"));
            let v = Value::U64(100_000 + i);
            cur.put(k.clone(), v.clone());
            expected.push((k, v));
        }
        assert!(matches!(cur.repr, Some(MapRepr::Overlay { .. })));
        let snap_before = cur.clone();
        let snap_expected = expected.clone();

        // Exercise remove_probed on both base and added keys + double-remove returning None.
        let k_base = Value::Text("b_10".into());
        let (pos, slot) = {
            let w = cur.update_work(&k_base, false);
            (w.position, w.slot)
        };
        assert_eq!(cur.remove_probed(pos, slot), Some(Value::U64(10)));
        assert_eq!(cur.remove_probed(pos, slot), None);
        assert_eq!(cur.remove(&k_base), None);
        expected.retain(|(k, _)| k != &k_base);

        let k_added = Value::Text("a_10".into());
        let (pos_a, slot_a) = {
            let wa = cur.update_work(&k_added, false);
            (wa.position, wa.slot)
        };
        assert_eq!(cur.remove_probed(pos_a, slot_a), Some(Value::U64(100_010)));
        assert_eq!(cur.remove(&k_added), None);
        expected.retain(|(k, _)| k != &k_added);

        // Re-insert tombstoned base key, verify it appends at end, then remove it again from added_entries.
        assert_eq!(cur.put_returning_old(k_base.clone(), Value::U64(777)), None);
        expected.push((k_base.clone(), Value::U64(777)));
        assert_eq!(cur.get_text("b_10"), Some(&Value::U64(777)));
        assert_eq!(cur.at(expected.len() - 1), Some(&(k_base.clone(), Value::U64(777))));
        assert_eq!(cur.remove(&k_base), Some(Value::U64(777)));
        expected.pop();
        assert_eq!(cur.get(&k_base), None);

        // PartialEq between tombstoned Overlay and fresh dense Large map must hold.
        let mut dense = OrderedMap::default();
        for (k, v) in &expected {
            dense.put(k.clone(), v.clone());
        }
        assert!(matches!(cur.repr, Some(MapRepr::Overlay { .. })));
        assert_eq!(cur, dense);
        assert_eq!(cur.inner_ref().unwrap() as *const OrderedMapInner, base_ptr);

        // Delete enough keys to cross should_compact (>= 4096 dead & dead*2 >= base+added = 6200).
        for i in 0..4200u64 {
            let k = Value::Text(format!("b_{i}"));
            let removed = cur.remove(&k);
            if i == 10 {
                assert_eq!(removed, None);
            } else {
                assert_eq!(removed, Some(Value::U64(i)));
            }
        }
        expected.retain(|(k, _)| match k {
            Value::Text(t) => t
                .strip_prefix("b_")
                .and_then(|n| n.parse::<u64>().ok())
                .is_none_or(|n| n >= 4200),
            _ => true,
        });
        // Compaction must have materialized back into MapRepr::Large.
        assert!(matches!(cur.repr, Some(MapRepr::Large(_))));
        assert_eq!(cur.len(), expected.len());
        assert!(cur.iter().eq(expected.iter()));
        for (ord, (k, v)) in expected.iter().enumerate() {
            if ord % 17 == 0 {
                assert_eq!(cur.at(ord), Some(&(k.clone(), v.clone())));
                assert_eq!(cur.get(k), Some(v));
            }
        }
        // Base and pre-compaction Overlay snapshot must be completely untouched.
        assert_eq!(base.len(), 6000);
        assert_eq!(base.get_text("b_10"), Some(&Value::U64(10)));
        assert_eq!(snap_before.len(), snap_expected.len());
        assert!(snap_before.iter().eq(snap_expected.iter()));
    }

    #[test]
    fn persistent_overlay_base_with_holes_and_randomized_differential() {
        let mut base = OrderedMap::default();
        let mut expected: Vec<(Value, Value)> = Vec::new();
        for i in 0..300u64 {
            let k = Value::Text(format!("k_{i}"));
            let v = Value::U64(i);
            base.put(k.clone(), v.clone());
            expected.push((k, v));
        }
        for i in (0..300u64).step_by(3) {
            let k = Value::Text(format!("k_{i}"));
            assert_eq!(base.remove(&k), Some(Value::U64(i)));
            expected.retain(|(ek, _)| ek != &k);
        }
        let base_snap = base.clone();
        let base_expected = expected.clone();
        let mut cur = base.clone();
        let mut seed = 0xD1B5_4A32_D192_ED03u64;
        let mut next_rand = || -> u64 {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let mut snapshots: Vec<(OrderedMap, Vec<(Value, Value)>)> = Vec::new();
        for step in 0..2_500usize {
            let r = next_rand() % 100;
            let key_id = next_rand() % 450;
            let k = Value::Text(format!("k_{key_id}"));
            if r < 60 {
                let v = Value::U64(10_000 + step as u64);
                let old = cur.put_returning_old(k.clone(), v.clone());
                let exp_old = if let Some(pos) = expected.iter().position(|(ek, _)| ek == &k) {
                    let prev = expected[pos].1.clone();
                    expected[pos].1 = v;
                    Some(prev)
                } else {
                    expected.push((k, v));
                    None
                };
                assert_eq!(old, exp_old);
            } else {
                let removed = cur.remove(&k);
                let exp_rem = expected
                    .iter()
                    .position(|(ek, _)| ek == &k)
                    .map(|pos| expected.remove(pos).1);
                assert_eq!(removed, exp_rem);
            }
            assert_eq!(cur.len(), expected.len());
            if step % 200 == 0 {
                assert!(cur.iter().eq(expected.iter()));
                for (ord, (ek, ev)) in expected.iter().enumerate() {
                    if ord % 13 == 0 {
                        assert_eq!(cur.at(ord), Some(&(ek.clone(), ev.clone())));
                        assert_eq!(cur.get(ek), Some(ev));
                    }
                }
                if snapshots.len() < 8 {
                    snapshots.push((cur.clone(), expected.clone()));
                }
            }
        }
        assert!(base_snap.iter().eq(base_expected.iter()));
        for (snap, exp) in snapshots {
            assert_eq!(snap.len(), exp.len());
            assert!(snap.iter().eq(exp.iter()));
        }
    }
}
