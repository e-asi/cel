//! Managed `Map<K, V>` arena runtime helpers for Tier 1 Cranelift JIT.
//!
//! Preserves insertion order (matching the VM `OrderedMap` semantics) while
//! keeping O(1) amortized lookup, insertion, and removal via an index `HashMap`
//! alongside a dense entry vector.

use std::borrow::Borrow;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use celc_mir::const_table::FastBuildHasher;
use super::{text::CONST_TEXT_TAG, JitContext, FAULT_BOUNDS, FAULT_INVALID_VALUE, FAULT_MEMORY};

/// Interned map string key. Compile-time constant strings borrow directly from
/// `CompiledProgram::const_texts` and carry their `CONST_TEXT_TAG` handle so
/// both insertion and ordinal extraction avoid duplicate heap allocations.
pub(super) enum MapString<'a> {
    Const(&'a str, u64),
    Owned(Arc<String>),
}

impl<'a> MapString<'a> {
    #[inline]
    pub(super) fn as_str(&self) -> &str {
        match self {
            Self::Const(s, _) => s,
            Self::Owned(s) => s.as_str(),
        }
    }

    #[allow(dead_code)]
    #[inline]
    pub(super) fn len(&self) -> usize {
        self.as_str().len()
    }
}

impl Borrow<str> for MapString<'_> {
    #[inline]
    fn borrow(&self) -> &str {
        self.as_str()
    }
}

impl PartialEq for MapString<'_> {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.as_str() == other.as_str()
    }
}

impl Eq for MapString<'_> {}

impl Hash for MapString<'_> {
    #[inline]
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.as_str().hash(state);
    }
}

#[inline]
fn pack_cursor(rank: usize, start: usize) -> u64 {
    if rank <= u32::MAX as usize && start <= u32::MAX as usize {
        ((rank as u64) << 32) | (start as u64)
    } else {
        0
    }
}

#[inline]
fn unpack_cursor(packed: u64) -> (usize, usize) {
    ((packed >> 32) as usize, (packed as u32) as usize)
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(super) struct ScalarMapHeader {
    pub ptr: *const u64,
    pub len: u32,
    pub writable_cap: u32,
}

const _: () = assert!(
    std::mem::size_of::<ScalarMapHeader>() == 16
        && std::mem::offset_of!(ScalarMapHeader, ptr) == 0
        && std::mem::offset_of!(ScalarMapHeader, len) == 8
        && std::mem::offset_of!(ScalarMapHeader, writable_cap) == 12
);

/// Bit 62 marks a `Map<String, _>` key ordinal referencing `const_texts[id & !CONST_MAP_KEY_BIT]`
/// directly (`0 B` in `ctx.map_strings`, distinct from `u64::MAX` not-found sentinel).
pub(in crate::cranelift_jit) const CONST_MAP_KEY_BIT: u64 = 1u64 << 62;

pub(super) enum ScalarIter<'a> {
    Flat(std::slice::Iter<'a, [u64; 2]>),
    Table(OrderedIter<'a, u64, u64>),
}

impl<'a> Iterator for ScalarIter<'a> {
    type Item = (&'a u64, &'a u64);

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Flat(it) => it.next().map(|pair| (&pair[0], &pair[1])),
            Self::Table(it) => it.next().map(|(k, v)| (k, v)),
        }
    }
}

pub(in crate::cranelift_jit) struct ScalarTable {
    pub table: Option<Box<OrderedTable<u64, u64>>>,
    pub flat: [[u64; 2]; 8],
    pub flat_len: u64,
    pub cow_detaches: u8,
    pub flat_reserved: u8,
}

impl std::fmt::Debug for ScalarTable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScalarTable")
            .field("len", &self.len())
            .field("flat_only", &self.table.is_none())
            .finish()
    }
}

impl PartialEq for ScalarTable {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        if self.flat_len <= 8 && other.flat_len <= 8 {
            return self.flat_len == other.flat_len
                && self.flat[..self.flat_len as usize] == other.flat[..other.flat_len as usize];
        }
        self.len() == other.len() && self.iter().eq(other.iter())
    }
}

impl Clone for ScalarTable {
    fn clone(&self) -> Self {
        Self {
            table: self.table.clone(),
            flat: self.flat,
            flat_len: self.flat_len,
            cow_detaches: self.cow_detaches,
            flat_reserved: self.flat_reserved,
        }
    }
}

impl ScalarTable {
    #[inline]
    pub(super) fn new() -> Self {
        Self {
            table: None,
            flat: [[0; 2]; 8],
            flat_len: 0,
            cow_detaches: 0,
            flat_reserved: 0,
        }
    }

    #[inline]
    pub(super) fn len(&self) -> usize {
        match &self.table {
            Some(t) => t.len(),
            None => self.flat_len as usize,
        }
    }

    #[inline]
    pub(super) fn raw_entries_len(&self) -> usize {
        match &self.table {
            Some(t) => t.entries.len(),
            None => self.flat_len as usize,
        }
    }

    #[inline]
    pub(super) fn estimated_bytes(&self) -> usize {
        let res = match &self.table {
            Some(t) => t.reserved,
            None => self.flat_reserved as usize,
        };
        size_of::<OrderedTable<u64, u64>>()
            + res.saturating_mul(OrderedTable::<u64, u64>::slot_bytes(0).unwrap())
    }

    #[inline]
    pub(super) fn get(&self, key: &u64) -> Option<&u64> {
        if self.flat_len <= 8 {
            let n = self.flat_len as usize;
            for pair in &self.flat[..n] {
                if pair[0] == *key {
                    return Some(&pair[1]);
                }
            }
            return None;
        }
        self.table.as_ref()?.get(key)
    }

    #[inline]
    pub(super) fn at(&self, index: usize) -> Option<((u64, u64), usize)> {
        if self.flat_len <= 8 {
            let n = self.flat_len as usize;
            if index >= n {
                return None;
            }
            let p = self.flat[index];
            return Some(((p[0], p[1]), 1));
        }
        let (&pair, cost) = self.table.as_ref()?.at(index)?;
        Some((pair, cost))
    }

    #[inline]
    pub(super) fn iter(&self) -> ScalarIter<'_> {
        match &self.table {
            Some(t) => ScalarIter::Table(t.iter()),
            None => ScalarIter::Flat(self.flat[..self.flat_len as usize].iter()),
        }
    }

    #[inline]
    pub(super) fn for_each_val_mut(&mut self, mut f: impl FnMut(&mut u64) -> bool) -> bool {
        match &mut self.table {
            Some(t) => {
                let ok = t.iter_mut().all(|(_, v)| f(v));
                self.sync_flat();
                ok
            }
            None => self.flat[..self.flat_len as usize]
                .iter_mut()
                .all(|pair| f(&mut pair[1])),
        }
    }

    pub(super) fn reserve_slots(
        &mut self,
        needed: usize,
        owned_words: usize,
        heap_bytes: &mut usize,
        limit: usize,
    ) -> bool {
        if needed <= 8 && self.table.is_none() {
            let cur = self.flat_reserved as usize;
            if needed <= cur {
                return true;
            }
            let Some(stride) = OrderedTable::<u64, u64>::slot_bytes(owned_words) else {
                return false;
            };
            let delta = needed - cur;
            let available = limit.saturating_sub(*heap_bytes) / stride;
            if delta > available {
                return false;
            }
            let preferred = cur.saturating_mul(2).max(4).max(needed).min(8);
            let target = if preferred - cur <= available {
                preferred
            } else {
                needed
            };
            *heap_bytes = heap_bytes.saturating_add((target - cur) * stride);
            self.flat_reserved = target as u8;
            return true;
        }
        if self.table.is_none() {
            let mut tbl = OrderedTable::new();
            tbl.reserved = self.flat_reserved as usize;
            let n = self.flat_len as usize;
            if !tbl.reserve_slots(needed.max(n), owned_words, heap_bytes, limit) {
                return false;
            }
            for &[k, v] in &self.flat[..n] {
                tbl.insert(k, v);
            }
            self.table = Some(Box::new(tbl));
            return true;
        }
        self.table
            .as_mut()
            .unwrap()
            .reserve_slots(needed, owned_words, heap_bytes, limit)
    }

    #[inline]
    pub(super) fn insert(&mut self, key: u64, val: u64) {
        if let Some(tbl) = self.table.as_mut() {
            let was_flat = self.flat_len <= 8;
            tbl.insert(key, val);
            if was_flat {
                self.upsert_flat(key, val);
            }
            return;
        }
        let n = self.flat_len as usize;
        for pair in &mut self.flat[..n] {
            if pair[0] == key {
                pair[1] = val;
                return;
            }
        }
        if n < 8 {
            self.flat[n] = [key, val];
            self.flat_len = (n + 1) as u64;
        } else {
            let mut tbl = OrderedTable::new();
            for &[k, v] in &self.flat {
                tbl.insert(k, v);
            }
            tbl.insert(key, val);
            self.flat_len = u64::MAX;
            self.table = Some(Box::new(tbl));
        }
    }

    pub(super) fn try_put_checked(
        &mut self,
        key: u64,
        val: u64,
        max_len: usize,
        heap_bytes: &mut usize,
        max_memory_bytes: usize,
    ) -> Result<bool, u32> {
        if let Some(tbl) = self.table.as_mut() {
            if tbl.entries.len() == tbl.reserved || tbl.len() >= max_len {
                if let Some(existing) = tbl.get_mut(&key) {
                    *existing = val;
                    if self.flat_len <= 8 {
                        let n = self.flat_len as usize;
                        for pair in &mut self.flat[..n] {
                            if pair[0] == key {
                                pair[1] = val;
                                break;
                            }
                        }
                    }
                    return Ok(false);
                }
                if tbl.len() >= max_len {
                    return Err(FAULT_INVALID_VALUE);
                }
                let next_len = tbl.entries.len() + 1;
                if !tbl.reserve_slots(next_len, 0, heap_bytes, max_memory_bytes) {
                    return Err(FAULT_MEMORY);
                }
            }
            let was_flat = self.flat_len <= 8;
            tbl.insert(key, val);
            if was_flat {
                self.upsert_flat(key, val);
                return Ok(true);
            }
            return Ok(false);
        }

        let n = self.flat_len as usize;
        for pair in &mut self.flat[..n] {
            if pair[0] == key {
                pair[1] = val;
                return Ok(false);
            }
        }
        if n >= max_len {
            return Err(FAULT_INVALID_VALUE);
        }
        if n < 8 {
            if n >= self.flat_reserved as usize
                && !self.reserve_slots(n + 1, 0, heap_bytes, max_memory_bytes)
            {
                return Err(FAULT_MEMORY);
            }
            self.flat[n] = [key, val];
            self.flat_len = (n + 1) as u64;
            return Ok(true);
        }

        let mut tbl = OrderedTable::new();
        tbl.reserved = self.flat_reserved as usize;
        if !tbl.reserve_slots(9, 0, heap_bytes, max_memory_bytes) {
            return Err(FAULT_MEMORY);
        }
        for &[k, v] in &self.flat {
            tbl.insert(k, v);
        }
        tbl.insert(key, val);
        self.flat_len = u64::MAX;
        self.table = Some(Box::new(tbl));
        Ok(true)
    }

    pub(super) fn remove(&mut self, key: &u64) -> Option<(u64, usize)> {
        if let Some(tbl) = self.table.as_mut() {
            let r = tbl.remove(key);
            self.sync_flat();
            return r;
        }
        let n = self.flat_len as usize;
        for i in 0..n {
            if self.flat[i][0] == *key {
                let removed = self.flat[i][1];
                if i + 1 < n {
                    self.flat.copy_within(i + 1..n, i);
                }
                self.flat[n - 1] = [0, 0];
                self.flat_len = (n - 1) as u64;
                return Some((removed, 1));
            }
        }
        None
    }

    #[inline]
    pub(super) fn upsert_flat(&mut self, key: u64, val: u64) {
        if self.flat_len <= 8 {
            let n = self.flat_len as usize;
            for pair in &mut self.flat[..n] {
                if pair[0] == key {
                    pair[1] = val;
                    return;
                }
            }
            if n < 8 {
                self.flat[n] = [key, val];
                self.flat_len = (n + 1) as u64;
            } else {
                self.flat_len = u64::MAX;
            }
        }
    }

    #[inline]
    pub(super) fn sync_flat(&mut self) {
        let Some(tbl) = self.table.as_ref() else {
            return;
        };
        let n = tbl.len();
        if n <= 8 {
            let mut i = 0usize;
            for &(k, v) in tbl.iter() {
                self.flat[i] = [k, v];
                i += 1;
            }
            self.flat_len = i as u64;
        } else {
            self.flat_len = u64::MAX;
        }
    }
}

/// Compact inline word buffer for multi-slot map keys/values (up to 4 u64 words inline,
/// zero heap allocation for atoms, scalars, enums like `Term`, Options, Results, and small structs).
#[derive(Clone, Debug)]
pub(super) enum SmallSlots {
    Inline { len: u8, data: [u64; 4] },
    Pooled { off: u32, len: u32 },
    Heap(Box<[u64]>),
}

impl Default for SmallSlots {
    #[inline]
    fn default() -> Self {
        Self::Inline { len: 0, data: [0; 4] }
    }
}

impl SmallSlots {
    #[inline]
    pub(super) fn from_slice(src: &[u64]) -> Self {
        match src {
            [a] => Self::Inline { len: 1, data: [*a, 0, 0, 0] },
            [a, b] => Self::Inline { len: 2, data: [*a, *b, 0, 0] },
            [a, b, c] => Self::Inline { len: 3, data: [*a, *b, *c, 0] },
            [a, b, c, d] => Self::Inline { len: 4, data: [*a, *b, *c, *d] },
            [] => Self::Inline { len: 0, data: [0; 4] },
            _ => Self::Heap(src.into()),
        }
    }

    #[inline]
    pub(super) fn from_slice_in_pool(src: &[u64], pool: &mut super::arena::ArenaVec<u64>) -> Self {
        if src.len() <= 4 {
            return Self::from_slice(src);
        }
        if let (Ok(off), Ok(len)) = (u32::try_from(pool.len()), u32::try_from(src.len())) {
            if pool.len().checked_add(src.len()).is_some_and(| end | end <= u32::MAX as usize) {
                pool.extend_from_slice(src);
                return Self::Pooled { off, len };
            }
        }
        Self::Heap(src.into())
    }

    #[inline]
    pub(super) fn resolve<'a>(&'a self, pool: &'a [u64]) -> &'a [u64] {
        match self {
            Self::Inline { len, data } => &data[..*len as usize],
            Self::Pooled { off, len } => &pool[*off as usize..(*off as usize) + (*len as usize)],
            Self::Heap(b) => b,
        }
    }

    #[inline]
    pub(super) fn copy_overwrite(&mut self, src: &[u64], pool: &mut [u64]) {
        match self {
            Self::Inline { len, data } => data[..*len as usize].copy_from_slice(src),
            Self::Pooled { off, len } => {
                let st = *off as usize;
                pool[st..st + (*len as usize)].copy_from_slice(src);
            }
            Self::Heap(b) => b.copy_from_slice(src),
        }
    }

    #[inline]
    pub(super) fn as_slice(&self) -> &[u64] {
        match self {
            Self::Inline { len, data } => &data[..*len as usize],
            Self::Pooled { .. } => &[],
            Self::Heap(b) => b,
        }
    }

    #[inline]
    pub(super) fn as_mut_slice(&mut self) -> &mut [u64] {
        match self {
            Self::Inline { len, data } => &mut data[..*len as usize],
            Self::Pooled { .. } => &mut [],
            Self::Heap(b) => b,
        }
    }
}

impl std::ops::Deref for SmallSlots {
    type Target = [u64];
    #[inline]
    fn deref(&self) -> &[u64] { self.as_slice() }
}

impl std::ops::DerefMut for SmallSlots {
    #[inline]
    fn deref_mut(&mut self) -> &mut [u64] { self.as_mut_slice() }
}

impl Borrow<[u64]> for SmallSlots {
    #[inline]
    fn borrow(&self) -> &[u64] { self.as_slice() }
}

impl PartialEq for SmallSlots {
    #[inline]
    fn eq(&self, other: &Self) -> bool { self.as_slice() == other.as_slice() }
}

impl Eq for SmallSlots {}

impl Hash for SmallSlots {
    #[inline]
    fn hash<H: Hasher>(&self, state: &mut H) { self.as_slice().hash(state); }
}

/// Multi-slot map storage with a compact inline `[[u64; 3]; 8]` fast path for
/// `key_slots == 1, val_slots == 2` maps of `<= 8` entries (e.g. `Map<atom, Term>`,
/// `Map<u64, Term>`, `Map<String, Term>`, `Map<atom, Option<u64>>`), auto-spilling
/// to `OrderedTable<SmallSlots, SmallSlots>` on the 9th entry or general shapes.
#[repr(C)]
#[derive(Clone)]
pub(super) struct MultiTable {
    pub flat1x2: [[u64; 3]; 8],
    pub flat1x2_len: u8,
    pub table: OrderedTable<SmallSlots, SmallSlots>,
    /// Contiguous flat slot pool for wide values (`val_slots > 4`), eliminating per-entry `Box<[u64]>` (#2).
    pub val_pool: super::arena::ArenaVec<u64>,
    pub pooled_val_slots: u16,
}

const _: () = assert!(
    std::mem::offset_of!(MultiTable, flat1x2) == 0
        && std::mem::offset_of!(MultiTable, flat1x2_len) == 192
);

pub(super) enum MultiIter<'a> {
    Flat(std::slice::Iter<'a, [u64; 3]>),
    Table(OrderedIter<'a, SmallSlots, SmallSlots>, &'a [u64]),
}

impl<'a> Iterator for MultiIter<'a> {
    type Item = (&'a [u64], &'a [u64]);

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Flat(it) => it.next().map(|e| (&e[..1], &e[1..3])),
            Self::Table(it, pool) => it.next().map(|(k, v)| (k.as_slice(), v.resolve(pool))),
        }
    }
}

impl PartialEq for MultiTable {
    fn eq(&self, other: &Self) -> bool {
        if self.len() != other.len() {
            return false;
        }
        if self.flat1x2_len <= 8 && other.flat1x2_len <= 8 {
            let n = self.flat1x2_len as usize;
            return self.flat1x2[..n] == other.flat1x2[..n];
        }
        self.iter().eq(other.iter())
    }
}

impl MultiTable {
    #[inline]
    pub(super) fn new_flat1x2() -> Self {
        Self {
            flat1x2: [[0; 3]; 8],
            flat1x2_len: 0,
            table: OrderedTable::new(),
            val_pool: super::arena::ArenaVec::new_in(super::arena::Arena),
            pooled_val_slots: 0,
        }
    }

    #[inline]
    pub(super) fn new_general() -> Self {
        Self {
            flat1x2: [[0; 3]; 8],
            flat1x2_len: u8::MAX,
            table: OrderedTable::new(),
            val_pool: super::arena::ArenaVec::new_in(super::arena::Arena),
            pooled_val_slots: 0,
        }
    }

    #[inline]
    pub(super) fn from_table_with_pool(
        table: OrderedTable<SmallSlots, SmallSlots>,
        val_pool: super::arena::ArenaVec<u64>,
        val_slots: usize,
    ) -> Self {
        Self {
            flat1x2: [[0; 3]; 8],
            flat1x2_len: u8::MAX,
            table,
            val_pool,
            pooled_val_slots: if val_slots > 4 { val_slots.min(u16::MAX as usize) as u16 } else { 0 },
        }
    }

    #[allow(dead_code)]
    #[inline]
    pub(super) fn from_table(table: OrderedTable<SmallSlots, SmallSlots>) -> Self {
        Self::from_table_with_pool(table, super::arena::ArenaVec::new_in(super::arena::Arena), 0)
    }

    #[inline]
    pub(super) fn is_flat1x2(&self) -> bool {
        self.flat1x2_len <= 8
    }

    #[inline]
    pub(super) fn clear_keep_cap(&mut self) {
        if self.flat1x2_len == u8::MAX {
            self.table.clear_keep_cap();
        }
        self.val_pool.clear();
        self.flat1x2_len = 0;
    }

    #[inline]
    pub(super) fn set_mode(&mut self, flat1x2: bool) {
        if self.flat1x2_len == u8::MAX {
            self.table.clear_keep_cap();
        }
        self.val_pool.clear();
        self.flat1x2_len = if flat1x2 { 0 } else { u8::MAX };
    }

    #[inline]
    pub(super) fn len(&self) -> usize {
        if self.flat1x2_len <= 8 {
            self.flat1x2_len as usize
        } else {
            self.table.len()
        }
    }

    #[inline]
    pub(super) fn raw_entries_len(&self) -> usize {
        if self.flat1x2_len <= 8 {
            self.flat1x2_len as usize
        } else {
            self.table.entries.len()
        }
    }

    #[inline]
    pub(super) fn iter(&self) -> MultiIter<'_> {
        if self.flat1x2_len <= 8 {
            MultiIter::Flat(self.flat1x2[..self.flat1x2_len as usize].iter())
        } else {
            MultiIter::Table(self.table.iter(), &self.val_pool)
        }
    }

    #[inline]
    pub(super) fn get_1x2(&self, key: u64) -> Option<[u64; 2]> {
        if self.flat1x2_len <= 8 {
            let n = self.flat1x2_len as usize;
            for e in &self.flat1x2[..n] {
                if e[0] == key {
                    return Some([e[1], e[2]]);
                }
            }
            None
        } else {
            self.table.get(&[key][..]).and_then(|v| {
                let s = v.resolve(&self.val_pool);
                (s.len() == 2).then(|| [s[0], s[1]])
            })
        }
    }

    #[inline]
    pub(super) fn get(&self, key: &[u64]) -> Option<&[u64]> {
        if self.flat1x2_len <= 8 {
            let [k] = *key else { return None; };
            let n = self.flat1x2_len as usize;
            for e in &self.flat1x2[..n] {
                if e[0] == k {
                    return Some(&e[1..3]);
                }
            }
            None
        } else {
            self.table.get(key).map(|v| v.resolve(&self.val_pool))
        }
    }

    #[inline]
    #[allow(clippy::type_complexity)]
    pub(super) fn at(&self, index: usize) -> Option<((&[u64], &[u64]), usize)> {
        if self.flat1x2_len <= 8 {
            let e = self.flat1x2[..self.flat1x2_len as usize].get(index)?;
            Some(((&e[..1], &e[1..3]), 1))
        } else {
            let ((k, v), cost) = self.table.at(index)?;
            Some(((k.as_slice(), v.resolve(&self.val_pool)), cost))
        }
    }

    #[inline]
    pub(super) fn for_each_val_mut(&mut self, mut f: impl FnMut(&mut [u64]) -> bool) -> bool {
        if self.flat1x2_len <= 8 {
            let n = self.flat1x2_len as usize;
            for e in &mut self.flat1x2[..n] {
                if !f(&mut e[1..3]) {
                    return false;
                }
            }
            true
        } else {
            let pool = &mut self.val_pool;
            for (_, v) in self.table.iter_mut() {
                match v {
                    SmallSlots::Inline { len, data } => {
                        if !f(&mut data[..*len as usize]) {
                            return false;
                        }
                    }
                    SmallSlots::Pooled { off, len } => {
                        let st = *off as usize;
                        if !f(&mut pool[st..st + (*len as usize)]) {
                            return false;
                        }
                    }
                    SmallSlots::Heap(b) => {
                        if !f(b) {
                            return false;
                        }
                    }
                }
            }
            true
        }
    }

    pub(super) fn spill_to_table(&mut self, heap_bytes: &mut usize, limit: usize) -> bool {
        if self.flat1x2_len == u8::MAX {
            return true;
        }
        let n = self.flat1x2_len as usize;
        let flat_charged = n.saturating_mul(24);
        let prev_heap = *heap_bytes;
        *heap_bytes = heap_bytes.saturating_sub(flat_charged);
        self.table.clear_keep_cap();
        let needed = (n + 1).max(4);
        if !self.table.reserve_slots(needed, 4, heap_bytes, limit) {
            *heap_bytes = prev_heap;
            return false;
        }
        for e in &self.flat1x2[..n] {
            self.table.push_new_unchecked(
                SmallSlots::from_slice(&e[..1]),
                SmallSlots::from_slice(&e[1..3]),
            );
        }
        self.flat1x2_len = u8::MAX;
        true
    }

    pub(super) fn remove(&mut self, key: &[u64]) -> Option<(SmallSlots, usize)> {
        if self.flat1x2_len <= 8 {
            let [k] = *key else { return None; };
            let n = self.flat1x2_len as usize;
            for i in 0..n {
                if self.flat1x2[i][0] == k {
                    let removed = SmallSlots::from_slice(&self.flat1x2[i][1..3]);
                    for j in i + 1..n {
                        self.flat1x2[j - 1] = self.flat1x2[j];
                    }
                    self.flat1x2_len = (n - 1) as u8;
                    return Some((removed, 0));
                }
            }
            None
        } else {
            let (v, mut work) = self.table.remove(key)?;
            let out = match v {
                SmallSlots::Pooled { off, len } => {
                    let st = off as usize;
                    SmallSlots::Heap(self.val_pool[st..st + len as usize].into())
                }
                other => other,
            };
            // Compact val_pool when >50% dead slots accumulate on wide-value tables.
            if self.val_pool.len() > 64 && self.pooled_val_slots > 4 {
                let live_words = self.table.live_len.saturating_mul(self.pooled_val_slots as usize);
                if live_words.saturating_mul(2) < self.val_pool.len() {
                    let mut new_pool = super::arena::ArenaVec::with_capacity_in(live_words, super::arena::Arena);
                    for (_, sv) in self.table.iter_mut() {
                        if let SmallSlots::Pooled { off, len } = sv {
                            let st = *off as usize;
                            let new_off = new_pool.len() as u32;
                            new_pool.extend_from_slice(&self.val_pool[st..st + (*len as usize)]);
                            *off = new_off;
                        }
                    }
                    work = work.saturating_add(self.table.live_len);
                    self.val_pool = new_pool;
                }
            }
            Some((out, work))
        }
    }
}

/// Compact inline-first tombstone bitset:
/// - `count == 0` is a zero-cost fast path (zero bit checks during iteration/lookup).
/// - Slots `0..128` live inline in `[u64; 2]` (zero heap allocation on deletes in maps/sets `<= 128`).
/// - Slots `>= 128` spill to `extra: Vec<u64>`, retaining capacity across compactions.
#[derive(Clone)]
pub(super) struct TombstoneBits {
    inline: [u64; 2],
    extra: Vec<u64>,
    count: usize,
}

impl TombstoneBits {
    #[inline]
    pub(super) fn new() -> Self {
        Self {
            inline: [0; 2],
            extra: Vec::new(),
            count: 0,
        }
    }

    #[inline]
    pub(super) fn is_empty(&self) -> bool {
        self.count == 0
    }

    #[inline]
    pub(super) fn clear(&mut self) {
        if self.count != 0 {
            self.inline = [0; 2];
            self.extra.clear();
            self.count = 0;
        }
    }

    #[inline]
    pub(super) fn is_deleted(&self, pos: usize) -> bool {
        if self.count == 0 {
            return false;
        }
        let word = pos >> 6;
        let mask = 1u64 << (pos & 63);
        if word < 2 {
            (self.inline[word] & mask) != 0
        } else {
            self.extra.get(word - 2).is_some_and(|&w| (w & mask) != 0)
        }
    }

    #[inline]
    pub(super) fn mark(&mut self, pos: usize) {
        let word = pos >> 6;
        let mask = 1u64 << (pos & 63);
        if word < 2 {
            let slot = &mut self.inline[word];
            if (*slot & mask) == 0 {
                *slot |= mask;
                self.count += 1;
            }
        } else {
            let idx = word - 2;
            if idx >= self.extra.len() {
                self.extra.resize(idx + 1, 0);
            }
            let slot = &mut self.extra[idx];
            if (*slot & mask) == 0 {
                *slot |= mask;
                self.count += 1;
            }
        }
    }

    #[inline]
    fn word_at(&self, word: usize) -> u64 {
        if word < 2 {
            self.inline[word]
        } else {
            self.extra.get(word - 2).copied().unwrap_or(0)
        }
    }

    /// Returns the smallest index `>= pos` and `< len` that is NOT deleted,
    /// skipping up to 64 consecutive tombstones per iteration via `trailing_zeros`.
    #[inline]
    pub(super) fn next_live(&self, mut pos: usize, len: usize) -> Option<usize> {
        while pos < len {
            let word = pos >> 6;
            let bit = pos & 63;
            let live_bits = (!self.word_at(word)) >> bit;
            if live_bits != 0 {
                let found = pos + live_bits.trailing_zeros() as usize;
                return (found < len).then_some(found);
            }
            pos = (word + 1) << 6;
        }
        None
    }
}

pub(super) enum OrderedIter<'a, K, V> {
    Dense(std::slice::Iter<'a, (K, V)>),
    Sparse {
        entries: &'a [(K, V)],
        deleted: &'a TombstoneBits,
        pos: usize,
    },
}

impl<'a, K, V> Iterator for OrderedIter<'a, K, V> {
    type Item = &'a (K, V);

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Dense(it) => it.next(),
            Self::Sparse { entries, deleted, pos } => {
                let next = deleted.next_live(*pos, entries.len())?;
                *pos = next + 1;
                Some(&entries[next])
            }
        }
    }
}

pub(super) struct OrderedIterMut<'a, K, V> {
    iter: std::slice::IterMut<'a, (K, V)>,
    deleted: &'a TombstoneBits,
    pos: usize,
}

impl<'a, K, V> Iterator for OrderedIterMut<'a, K, V> {
    type Item = &'a mut (K, V);

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        if self.deleted.is_empty() {
            self.pos += 1;
            return self.iter.next();
        }
        for item in self.iter.by_ref() {
            let p = self.pos;
            self.pos += 1;
            if !self.deleted.is_deleted(p) {
                return Some(item);
            }
        }
        None
    }
}

pub(super) struct OrderedTable<K, V> {
    pub entries: Vec<(K, V)>,
    /// Inline-first tombstone bitset (`1` = deleted slot). Zero heap allocation for `<= 128` slots.
    pub deleted: TombstoneBits,
    pub index: HashMap<K, usize, FastBuildHasher>,
    live_len: usize,
    ordinal_cursor: AtomicU64,
    reserved: usize,
}

impl<K, V> OrderedTable<K, V> {
    #[inline]
    pub(super) fn iter(&self) -> OrderedIter<'_, K, V> {
        if self.deleted.is_empty() {
            OrderedIter::Dense(self.entries.iter())
        } else {
            OrderedIter::Sparse {
                entries: &self.entries,
                deleted: &self.deleted,
                pos: 0,
            }
        }
    }

    #[inline]
    pub(super) fn iter_mut(&mut self) -> OrderedIterMut<'_, K, V> {
        OrderedIterMut {
            iter: self.entries.iter_mut(),
            deleted: &self.deleted,
            pos: 0,
        }
    }

    pub(super) fn retain_live(&mut self) {
        if self.deleted.is_empty() {
            return;
        }
        if self.live_len == 0 {
            self.entries.clear();
            self.deleted.clear();
            return;
        }
        let deleted = &self.deleted;
        let mut pos = 0usize;
        self.entries.retain(|_| {
            let keep = !deleted.is_deleted(pos);
            pos += 1;
            keep
        });
        self.deleted.clear();
    }
}

impl<K: Default, V: Default> OrderedTable<K, V> {
    #[allow(dead_code)]
    pub(super) fn from_option_vec(
        vec: Vec<Option<(K, V)>>,
        index: HashMap<K, usize, FastBuildHasher>,
        live_len: usize,
        reserved: usize,
    ) -> Self {
        let mut deleted = TombstoneBits::new();
        let entries = vec
            .into_iter()
            .enumerate()
            .map(|(pos, opt)| match opt {
                Some(pair) => pair,
                None => {
                    deleted.mark(pos);
                    (K::default(), V::default())
                }
            })
            .collect();
        Self {
            entries,
            deleted,
            index,
            live_len,
            ordinal_cursor: AtomicU64::new(0),
            reserved,
        }
    }
}

impl<K: Eq + Hash + Clone + Default, V: Default> OrderedTable<K, V> {
    pub(super) fn new() -> Self {
        Self {
            entries: Vec::new(),
            deleted: TombstoneBits::new(),
            index: HashMap::with_hasher(FastBuildHasher::default()),
            live_len: 0,
            ordinal_cursor: AtomicU64::new(0),
            reserved: 0,
        }
    }

    #[inline]
    pub(super) fn clear_keep_cap(&mut self) {
        self.entries.clear();
        self.deleted.clear();
        self.index.clear();
        self.live_len = 0;
        self.ordinal_cursor.store(0, Ordering::Relaxed);
        self.reserved = 0;
    }

    fn ensure_index(&mut self) {
        if self.index.is_empty() && self.live_len > 0 {
            self.index.reserve(self.live_len);
            if self.deleted.is_empty() {
                for (pos, (k, _)) in self.entries.iter().enumerate() {
                    self.index.insert(k.clone(), pos);
                }
            } else {
                let mut pos = 0usize;
                while let Some(next) = self.deleted.next_live(pos, self.entries.len()) {
                    self.index.insert(self.entries[next].0.clone(), next);
                    pos = next + 1;
                }
            }
        }
    }

    // Charge both containers and the maximum owned key/value storage before growth.
    // A hash index may round up its bucket count or keep an empty control group.
    fn slot_bytes(owned_words: usize) -> Option<usize> {
        let fixed = size_of::<(K, V)>() + 2 * (size_of::<(K, usize)>() + 1);
        owned_words.checked_mul(size_of::<u64>())?.checked_add(fixed)
    }

    #[inline]
    pub(super) fn reserve_slots(&mut self, needed: usize, owned_words: usize, heap_bytes: &mut usize, limit: usize) -> bool {
        if needed <= self.reserved { return true; }
        let Some(stride) = Self::slot_bytes(owned_words) else { return false; };
        let delta = needed - self.reserved;
        if needed <= 8 && self.index.is_empty() && needed <= self.entries.capacity() {
            let Some(cost) = delta.checked_mul(stride) else { return false; };
            if cost > limit.saturating_sub(*heap_bytes) { return false; }
            *heap_bytes += cost;
            self.reserved = needed;
            return true;
        }
        let available = limit.saturating_sub(*heap_bytes) / stride;
        if delta > available { return false; }
        let preferred = self.reserved.saturating_mul(2).max(4).max(needed);
        let target = if preferred - self.reserved <= available { preferred } else { needed };
        if target > self.entries.capacity()
            && self.entries.try_reserve_exact(target - self.entries.len()).is_err()
        {
            return false;
        }
        if (target > 8 || !self.index.is_empty())
            && self.index.try_reserve(target.saturating_sub(self.index.len())).is_err()
        {
            return false;
        }
        *heap_bytes += (target - self.reserved) * stride;
        self.reserved = target;
        true
    }

    #[inline]
    pub(super) fn len(&self) -> usize {
        self.live_len
    }

    #[inline]
    pub(super) fn get<Q>(&self, key: &Q) -> Option<&V>
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        if self.entries.len() <= 8 {
            for (k, v) in self.iter() {
                if Borrow::<Q>::borrow(k) == key {
                    return Some(v);
                }
            }
            return None;
        }
        let &pos = self.index.get(key)?;
        if self.deleted.is_deleted(pos) {
            return None;
        }
        self.entries.get(pos).map(|(_, v)| v)
    }

    #[inline]
    fn get_mut<Q>(&mut self, key: &Q) -> Option<&mut V>
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        if self.entries.len() <= 8 {
            for (k, v) in self.iter_mut() {
                if Borrow::<Q>::borrow(&*k) == key {
                    return Some(v);
                }
            }
            return None;
        }
        let &pos = self.index.get(key)?;
        if self.deleted.is_deleted(pos) {
            return None;
        }
        self.entries.get_mut(pos).map(|(_, value)| value)
    }

    /// Insert a key guaranteed not to exist in the table yet (skips duplicate scan).
    #[inline]
    pub(super) fn push_new_unchecked(&mut self, key: K, val: V) {
        if self.index.is_empty() && self.entries.len() < 8 {
            self.entries.push((key, val));
            self.live_len += 1;
            return;
        }
        if self.index.is_empty() && self.live_len > 0 {
            self.ensure_index();
        }
        let pos = self.entries.len();
        self.index.insert(key.clone(), pos);
        self.entries.push((key, val));
        self.live_len += 1;
    }

    pub(super) fn insert(&mut self, key: K, val: V) {
        if self.index.is_empty() && self.entries.len() < 8 {
            for (k, v) in self.iter_mut() {
                if *k == key {
                    *v = val;
                    return;
                }
            }
            self.entries.push((key, val));
            self.live_len += 1;
            return;
        }
        if self.index.is_empty() && self.live_len > 0 {
            self.ensure_index();
        }
        use std::collections::hash_map::Entry;
        match self.index.entry(key) {
            Entry::Occupied(entry) => {
                self.entries[*entry.get()].1 = val;
            }
            Entry::Vacant(entry) => {
                let key = entry.key().clone();
                entry.insert(self.entries.len());
                self.entries.push((key, val));
                self.live_len += 1;
            }
        }
    }

    pub(super) fn remove<Q>(&mut self, key: &Q) -> Option<(V, usize)>
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        if self.index.is_empty() {
            let mut found_pos = None;
            for (pos, (k, _)) in self.entries.iter().enumerate() {
                if !self.deleted.is_deleted(pos) && Borrow::<Q>::borrow(k) == key {
                    found_pos = Some(pos);
                    break;
                }
            }
            let pos = found_pos?;
            let (_, val) = std::mem::take(&mut self.entries[pos]);
            self.live_len -= 1;
            self.ordinal_cursor.store(0, Ordering::Relaxed);
            if self.live_len == 0 {
                self.entries.clear();
                self.deleted.clear();
            } else {
                self.deleted.mark(pos);
            }
            return Some((val, 0));
        }
        let pos = self.index.remove(key)?;
        if pos >= self.entries.len() || self.deleted.is_deleted(pos) {
            return None;
        }
        self.live_len -= 1;
        self.ordinal_cursor.store(0, Ordering::Relaxed);
        let (_, val) = std::mem::take(&mut self.entries[pos]);
        if self.live_len == 0 {
            self.entries.clear();
            self.deleted.clear();
            return Some((val, 0));
        }
        self.deleted.mark(pos);
        let compact_work = if self.entries.len() > 64 && self.live_len < self.entries.len().div_ceil(2) {
            let scanned = self.entries.len();
            self.compact();
            scanned
        } else {
            0
        };
        Some((val, compact_work))
    }

    fn compact(&mut self) {
        self.retain_live();
        for (pos, (key, _)) in self.entries.iter().enumerate() {
            *self.index.get_mut(key).expect("live map index") = pos;
        }
        self.ordinal_cursor.store(0, Ordering::Relaxed);
    }

    // A forward traversal visits each physical slot once, including tombstones.
    fn at(&self, ordinal: usize) -> Option<(&(K, V), usize)> {
        if ordinal >= self.len() { return None; }
        if self.deleted.is_empty() {
            return Some((&self.entries[ordinal], 1));
        }
        let cursor = unpack_cursor(self.ordinal_cursor.load(Ordering::Relaxed));
        let (rank, start) = if ordinal >= cursor.0 { cursor } else { (0, 0) };
        let mut need = ordinal - rank;
        let mut pos = start;
        while let Some(next) = self.deleted.next_live(pos, self.entries.len()) {
            if need == 0 {
                self.ordinal_cursor.store(pack_cursor(ordinal, next), Ordering::Relaxed);
                return Some((&self.entries[next], next - start + 1));
            }
            need -= 1;
            pos = next + 1;
        }
        None
    }
}

impl<K: Clone, V: Clone> Clone for OrderedTable<K, V> {
    fn clone(&self) -> Self {
        let mut entries = Vec::with_capacity(self.reserved.max(self.entries.len()));
        entries.extend(self.entries.iter().cloned());
        Self {
            entries,
            deleted: self.deleted.clone(),
            index: self.index.clone(),
            live_len: self.live_len,
            ordinal_cursor: AtomicU64::new(self.ordinal_cursor.load(Ordering::Relaxed)),
            reserved: self.reserved,
        }
    }
}

impl<K: PartialEq, V: PartialEq> PartialEq for OrderedTable<K, V> {
    fn eq(&self, other: &Self) -> bool {
        self.live_len == other.live_len && self.iter().eq(other.iter())
    }
}

const RADIX_BITS: u32 = 4;
const RADIX_SIZE: usize = 1 << RADIX_BITS;
const RADIX_MASK: usize = RADIX_SIZE - 1;

#[derive(Clone)]
enum EntryNode<K, V> {
    Leaf(Vec<Option<(K, V)>>),
    Branch(Vec<Arc<EntryNode<K, V>>>),
}

impl<K: Clone, V: Clone> EntryNode<K, V> {
    fn push_at(&mut self, index: usize, shift: u32, value: Option<(K, V)>) {
        match self {
            EntryNode::Leaf(items) => {
                debug_assert_eq!(shift, 0);
                debug_assert_eq!(items.len(), index & RADIX_MASK);
                items.push(value);
            }
            EntryNode::Branch(children) => {
                let sub = (index >> shift) & RADIX_MASK;
                let next_shift = shift - RADIX_BITS;
                if sub == children.len() {
                    let mut child = if next_shift == 0 {
                        EntryNode::Leaf(Vec::with_capacity(RADIX_SIZE))
                    } else {
                        EntryNode::Branch(Vec::with_capacity(4))
                    };
                    child.push_at(index, next_shift, value);
                    children.push(Arc::new(child));
                } else {
                    Arc::make_mut(&mut children[sub]).push_at(index, next_shift, value);
                }
            }
        }
    }
}

/// 16-way persistent radix tree for insertion-ordered scalar map entries.
/// Promoted lazily on first clone of a large pure-scalar map so exclusive maps
/// pay zero overhead while retained-snapshot updates path-copy only O(log_16 N) nodes.
pub(super) struct EntryTree<K, V> {
    root: Arc<EntryNode<K, V>>,
    len: usize,
    shift: u32,
}

impl<K, V> Clone for EntryTree<K, V> {
    #[inline]
    fn clone(&self) -> Self {
        Self {
            root: Arc::clone(&self.root),
            len: self.len,
            shift: self.shift,
        }
    }
}

impl<K, V> EntryTree<K, V> {
    fn new() -> Self {
        Self {
            root: Arc::new(EntryNode::Leaf(Vec::new())),
            len: 0,
            shift: 0,
        }
    }

    fn from_ordered(mut entries: Vec<(K, V)>, deleted: &TombstoneBits) -> Self {
        let len = entries.len();
        let no_del = deleted.is_empty();
        if len <= RADIX_SIZE {
            let leaf: Vec<Option<(K, V)>> = if no_del {
                entries.into_iter().map(Some).collect()
            } else {
                entries
                    .into_iter()
                    .enumerate()
                    .map(|(pos, pair)| (!deleted.is_deleted(pos)).then_some(pair))
                    .collect()
            };
            return Self {
                root: Arc::new(EntryNode::Leaf(leaf)),
                len,
                shift: 0,
            };
        }
        let mut nodes: Vec<Arc<EntryNode<K, V>>> = Vec::with_capacity(len.div_ceil(RADIX_SIZE));
        let mut iter = entries.drain(..);
        let mut pos = 0usize;
        loop {
            let mut chunk = Vec::with_capacity(RADIX_SIZE);
            for _ in 0..RADIX_SIZE {
                match iter.next() {
                    Some(pair) => {
                        let slot = if no_del || !deleted.is_deleted(pos) {
                            Some(pair)
                        } else {
                            None
                        };
                        pos += 1;
                        chunk.push(slot);
                    }
                    None => break,
                }
            }
            if chunk.is_empty() {
                break;
            }
            nodes.push(Arc::new(EntryNode::Leaf(chunk)));
        }
        let mut shift = 0u32;
        while nodes.len() > 1 {
            shift += RADIX_BITS;
            let mut parents = Vec::with_capacity(nodes.len().div_ceil(RADIX_SIZE));
            let mut niter = nodes.into_iter();
            loop {
                let mut children = Vec::with_capacity(RADIX_SIZE);
                for _ in 0..RADIX_SIZE {
                    match niter.next() {
                        Some(child) => children.push(child),
                        None => break,
                    }
                }
                if children.is_empty() {
                    break;
                }
                parents.push(Arc::new(EntryNode::Branch(children)));
            }
            nodes = parents;
        }
        Self {
            root: nodes.pop().unwrap_or_else(|| Arc::new(EntryNode::Leaf(Vec::new()))),
            len,
            shift,
        }
    }

    #[inline]
    fn len(&self) -> usize {
        self.len
    }

    #[inline]
    fn get(&self, index: usize) -> Option<&Option<(K, V)>> {
        if index >= self.len {
            return None;
        }
        let mut node = self.root.as_ref();
        let mut shift = self.shift;
        while shift > 0 {
            match node {
                EntryNode::Branch(children) => {
                    node = children.get((index >> shift) & RADIX_MASK)?.as_ref();
                    shift -= RADIX_BITS;
                }
                EntryNode::Leaf(_) => return None,
            }
        }
        match node {
            EntryNode::Leaf(items) => items.get(index & RADIX_MASK),
            EntryNode::Branch(_) => None,
        }
    }

    #[inline]
    fn is_path_unique(&self, index: usize) -> bool {
        if Arc::strong_count(&self.root) != 1 {
            return false;
        }
        let mut node = self.root.as_ref();
        let mut shift = self.shift;
        while shift > 0 {
            match node {
                EntryNode::Branch(children) => {
                    let sub = (index >> shift) & RADIX_MASK;
                    let Some(child) = children.get(sub) else { return true; };
                    if Arc::strong_count(child) != 1 {
                        return false;
                    }
                    node = child.as_ref();
                    shift -= RADIX_BITS;
                }
                EntryNode::Leaf(_) => return true,
            }
        }
        true
    }

    #[inline]
    fn path_copy_bytes(&self) -> usize {
        let depth = (self.shift / RADIX_BITS) as usize;
        let branch_bytes = size_of::<EntryNode<K, V>>() + RADIX_SIZE * size_of::<Arc<EntryNode<K, V>>>();
        let leaf_bytes = size_of::<EntryNode<K, V>>() + RADIX_SIZE * size_of::<Option<(K, V)>>();
        depth.saturating_mul(branch_bytes).saturating_add(leaf_bytes)
    }

    pub(super) fn iter(&self) -> EntryTreeIter<'_, K, V> {
        let mut iter = EntryTreeIter {
            stack: Vec::with_capacity((self.shift / RADIX_BITS) as usize + 1),
            leaf: &[],
            leaf_idx: 0,
        };
        if self.len > 0 {
            iter.descend(self.root.as_ref());
        }
        iter
    }

    fn nth_live_from(&self, start: usize, mut skip: usize) -> Option<(usize, &(K, V))> {
        let mut idx = start;
        while idx < self.len {
            let mut node = self.root.as_ref();
            let mut shift = self.shift;
            while shift > 0 {
                match node {
                    EntryNode::Branch(children) => {
                        node = children.get((idx >> shift) & RADIX_MASK)?.as_ref();
                        shift -= RADIX_BITS;
                    }
                    EntryNode::Leaf(_) => return None,
                }
            }
            let EntryNode::Leaf(items) = node else { return None; };
            let leaf_start = idx & RADIX_MASK;
            for (offset, slot) in items[leaf_start..].iter().enumerate() {
                if let Some(entry) = slot.as_ref() {
                    if skip == 0 {
                        return Some(((idx + offset) - start, entry));
                    }
                    skip -= 1;
                }
            }
            idx = (idx & !RADIX_MASK) + RADIX_SIZE;
        }
        None
    }
}

impl<K: Clone, V: Clone> EntryTree<K, V> {
    #[inline]
    fn get_mut(&mut self, index: usize) -> Option<&mut Option<(K, V)>> {
        if index >= self.len {
            return None;
        }
        let mut node = Arc::make_mut(&mut self.root);
        let mut shift = self.shift;
        while shift > 0 {
            match node {
                EntryNode::Branch(children) => {
                    let child = children.get_mut((index >> shift) & RADIX_MASK)?;
                    node = Arc::make_mut(child);
                    shift -= RADIX_BITS;
                }
                EntryNode::Leaf(_) => return None,
            }
        }
        match node {
            EntryNode::Leaf(items) => items.get_mut(index & RADIX_MASK),
            EntryNode::Branch(_) => None,
        }
    }

    #[inline]
    fn set_value(&mut self, index: usize, value: V) -> bool {
        if let Some(Some((_, slot_val))) = self.get_mut(index) {
            *slot_val = value;
            true
        } else {
            false
        }
    }

    fn push(&mut self, value: Option<(K, V)>) {
        if self.len == (RADIX_SIZE << self.shift) {
            let mut children = Vec::with_capacity(4);
            children.push(Arc::clone(&self.root));
            self.root = Arc::new(EntryNode::Branch(children));
            self.shift += RADIX_BITS;
        }
        Arc::make_mut(&mut self.root).push_at(self.len, self.shift, value);
        self.len += 1;
    }
}

impl<K: Copy, V: Copy> EntryTree<K, V> {
    #[allow(dead_code)]
    fn to_vec(&self) -> Vec<Option<(K, V)>> {
        fn collect<K: Copy, V: Copy>(node: &EntryNode<K, V>, out: &mut Vec<Option<(K, V)>>) {
            match node {
                EntryNode::Leaf(items) => out.extend_from_slice(items),
                EntryNode::Branch(children) => {
                    for child in children {
                        collect(child.as_ref(), out);
                    }
                }
            }
        }
        let mut out = Vec::with_capacity(self.len);
        if self.len > 0 {
            collect(self.root.as_ref(), &mut out);
        }
        out
    }
}

pub(super) struct EntryTreeIter<'a, K, V> {
    #[allow(clippy::type_complexity)]
    stack: Vec<(&'a [Arc<EntryNode<K, V>>], usize)>,
    leaf: &'a [Option<(K, V)>],
    leaf_idx: usize,
}

impl<'a, K, V> EntryTreeIter<'a, K, V> {
    fn descend(&mut self, mut node: &'a EntryNode<K, V>) {
        loop {
            match node {
                EntryNode::Leaf(items) => {
                    self.leaf = items.as_slice();
                    self.leaf_idx = 0;
                    return;
                }
                EntryNode::Branch(children) => {
                    if children.is_empty() {
                        self.leaf = &[];
                        self.leaf_idx = 0;
                        return;
                    }
                    if children.len() > 1 {
                        self.stack.push((children.as_slice(), 1));
                    }
                    node = children[0].as_ref();
                }
            }
        }
    }
}

impl<'a, K, V> Iterator for EntryTreeIter<'a, K, V> {
    type Item = &'a (K, V);

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        loop {
            while self.leaf_idx < self.leaf.len() {
                let slot = &self.leaf[self.leaf_idx];
                self.leaf_idx += 1;
                if let Some(entry) = slot.as_ref() {
                    return Some(entry);
                }
            }
            let (children, next_idx) = self.stack.pop()?;
            let child = children[next_idx].as_ref();
            if next_idx + 1 < children.len() {
                self.stack.push((children, next_idx + 1));
            }
            self.descend(child);
        }
    }
}


const HAMT_BITS: u32 = 4;
const HAMT_MASK: u64 = (1 << HAMT_BITS) - 1;

#[inline]
fn mix_u64(mut k: u64) -> u64 {
    k = (k ^ (k >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
    k = (k ^ (k >> 27)).wrapping_mul(0x94d049bb133111eb);
    k ^ (k >> 31)
}

#[derive(Clone)]
enum HamtEntry {
    Leaf(u64, usize),
    Branch(Arc<HamtNode>),
}

#[derive(Clone)]
pub(super) struct HamtNode {
    bitmap: u16,
    children: Vec<HamtEntry>,
}

impl HamtNode {
    #[inline]
    fn empty() -> Self {
        Self { bitmap: 0, children: Vec::new() }
    }

    #[inline]
    fn get(&self, key: u64, hash: u64, shift: u32) -> Option<usize> {
        let mut node = self;
        let mut s = shift;
        loop {
            let bit = 1u16 << ((hash >> s) & HAMT_MASK);
            if node.bitmap & bit == 0 {
                return None;
            }
            let idx = (node.bitmap & (bit - 1)).count_ones() as usize;
            match &node.children[idx] {
                HamtEntry::Leaf(k, v) => return (*k == key).then_some(*v),
                HamtEntry::Branch(child) => {
                    node = child;
                    s += HAMT_BITS;
                }
            }
        }
    }

    fn insert(node: &mut Arc<Self>, key: u64, hash: u64, val: usize, shift: u32) -> Option<usize> {
        let bit = 1u16 << ((hash >> shift) & HAMT_MASK);
        let idx = (node.bitmap & (bit - 1)).count_ones() as usize;
        let n = Arc::make_mut(node);
        if n.bitmap & bit == 0 {
            n.bitmap |= bit;
            n.children.insert(idx, HamtEntry::Leaf(key, val));
            return None;
        }
        match &mut n.children[idx] {
            HamtEntry::Leaf(ek, ev) => {
                if *ek == key {
                    let old = *ev;
                    *ev = val;
                    Some(old)
                } else {
                    let (old_k, old_v) = (*ek, *ev);
                    let old_hash = mix_u64(old_k);
                    let mut child = Arc::new(HamtNode::empty());
                    Self::insert(&mut child, old_k, old_hash, old_v, shift + HAMT_BITS);
                    Self::insert(&mut child, key, hash, val, shift + HAMT_BITS);
                    n.children[idx] = HamtEntry::Branch(child);
                    None
                }
            }
            HamtEntry::Branch(child) => Self::insert(child, key, hash, val, shift + HAMT_BITS),
        }
    }

    fn remove(node: &mut Arc<Self>, key: u64, hash: u64, shift: u32) -> Option<usize> {
        let bit = 1u16 << ((hash >> shift) & HAMT_MASK);
        if node.bitmap & bit == 0 {
            return None;
        }
        let idx = (node.bitmap & (bit - 1)).count_ones() as usize;
        if let HamtEntry::Leaf(ek, _) = &node.children[idx] {
            if *ek != key {
                return None;
            }
        }
        let n = Arc::make_mut(node);
        match &mut n.children[idx] {
            HamtEntry::Leaf(ek, ev) => {
                if *ek == key {
                    let old = *ev;
                    n.bitmap &= !bit;
                    n.children.remove(idx);
                    Some(old)
                } else {
                    None
                }
            }
            HamtEntry::Branch(child) => {
                let removed = Self::remove(child, key, hash, shift + HAMT_BITS)?;
                if child.children.is_empty() {
                    n.bitmap &= !bit;
                    n.children.remove(idx);
                } else if child.children.len() == 1 {
                    if let HamtEntry::Leaf(lk, lv) = child.children[0] {
                        n.children[idx] = HamtEntry::Leaf(lk, lv);
                    }
                }
                Some(removed)
            }
        }
    }

    #[allow(dead_code)]
    fn collect_into_hashmap(&self, out: &mut HashMap<u64, usize, FastBuildHasher>) {
        for entry in &self.children {
            match entry {
                HamtEntry::Leaf(k, v) => { out.insert(*k, *v); }
                HamtEntry::Branch(child) => child.collect_into_hashmap(out),
            }
        }
    }
}

#[derive(Clone)]
pub(super) struct PersistentIndex {
    pub(super) root: Arc<HamtNode>,
    len: usize,
}

impl PersistentIndex {
    pub(super) fn new() -> Self {
        Self { root: Arc::new(HamtNode::empty()), len: 0 }
    }

    fn from_hashmap(map: &HashMap<u64, usize, FastBuildHasher>) -> Self {
        let mut idx = Self::new();
        for (&k, &v) in map {
            idx.insert(k, v);
        }
        idx
    }

    #[allow(dead_code)]
    fn to_hashmap(&self) -> HashMap<u64, usize, FastBuildHasher> {
        let mut out = HashMap::with_capacity_and_hasher(self.len, FastBuildHasher::default());
        self.root.collect_into_hashmap(&mut out);
        out
    }

    #[inline]
    pub(super) fn len(&self) -> usize {
        self.len
    }

    #[inline]
    pub(super) fn get(&self, key: &u64) -> Option<usize> {
        self.root.get(*key, mix_u64(*key), 0)
    }

    #[inline]
    pub(super) fn contains_key(&self, key: &u64) -> bool {
        self.get(key).is_some()
    }

    #[inline]
    pub(super) fn insert(&mut self, key: u64, val: usize) -> Option<usize> {
        let prev = HamtNode::insert(&mut self.root, key, mix_u64(key), val, 0);
        if prev.is_none() {
            self.len += 1;
        }
        prev
    }

    #[inline]
    pub(super) fn remove(&mut self, key: &u64) -> Option<usize> {
        let prev = HamtNode::remove(&mut self.root, *key, mix_u64(*key), 0)?;
        self.len -= 1;
        Some(prev)
    }

    #[inline]
    pub(super) fn path_copy_bytes(&self) -> usize {
        let depth = if self.len <= 16 { 1 } else if self.len <= 256 { 2 } else if self.len <= 4096 { 3 } else if self.len <= 65536 { 4 } else { 6 };
        depth * (size_of::<HamtNode>() + 8 * size_of::<HamtEntry>())
    }
}

pub(super) struct PersistentScalarTable {
    pub entries: EntryTree<u64, u64>,
    pub index: PersistentIndex,
    ordinal_cursor: AtomicU64,
    reserved: usize,
    pub flat: [[u64; 2]; 8],
    pub flat_len: u64,
}

impl Clone for PersistentScalarTable {
    #[inline]
    fn clone(&self) -> Self {
        Self {
            entries: self.entries.clone(),
            index: self.index.clone(),
            ordinal_cursor: AtomicU64::new(self.ordinal_cursor.load(Ordering::Relaxed)),
            reserved: self.reserved,
            flat: self.flat,
            flat_len: self.flat_len,
        }
    }
}

impl PartialEq for PersistentScalarTable {
    fn eq(&self, other: &Self) -> bool {
        if Arc::ptr_eq(&self.entries.root, &other.entries.root) && self.entries.len == other.entries.len {
            return true;
        }
        self.index.len() == other.index.len() && self.iter().eq(other.iter())
    }
}

impl PersistentScalarTable {
    fn from_scalar_table(st: ScalarTable) -> Self {
        match st.table {
            Some(mut tbl) => {
                tbl.ensure_index();
                let entries = EntryTree::from_ordered(tbl.entries, &tbl.deleted);
                Self {
                    entries,
                    index: PersistentIndex::from_hashmap(&tbl.index),
                    ordinal_cursor: AtomicU64::new(tbl.ordinal_cursor.load(Ordering::Relaxed)),
                    reserved: tbl.reserved,
                    flat: st.flat,
                    flat_len: st.flat_len,
                }
            }
            None => {
                let n = st.flat_len as usize;
                let mut entries = EntryTree::new();
                let mut index = PersistentIndex::new();
                for (pos, &[k, v]) in st.flat[..n].iter().enumerate() {
                    entries.push(Some((k, v)));
                    index.insert(k, pos);
                }
                Self {
                    entries,
                    index,
                    ordinal_cursor: AtomicU64::new(0),
                    reserved: n,
                    flat: st.flat,
                    flat_len: st.flat_len,
                }
            }
        }
    }

    #[allow(dead_code)]
    fn into_scalar_table(self) -> ScalarTable {
        let entries = self.entries.to_vec();
        let index = self.index.to_hashmap();
        let live_len = index.len();
        ScalarTable {
            table: Some(Box::new(OrderedTable::from_option_vec(entries, index, live_len, self.reserved))),
            flat: self.flat,
            flat_len: self.flat_len,
            cow_detaches: 0,
            flat_reserved: self.reserved.min(8) as u8,
        }
    }

    #[allow(dead_code)]
    fn to_scalar_table(&self) -> ScalarTable {
        let index = self.index.to_hashmap();
        let live_len = index.len();
        ScalarTable {
            table: Some(Box::new(OrderedTable::from_option_vec(self.entries.to_vec(), index, live_len, self.reserved))),
            flat: self.flat,
            flat_len: self.flat_len,
            cow_detaches: 0,
            flat_reserved: self.reserved.min(8) as u8,
        }
    }

    #[inline]
    pub(super) fn len(&self) -> usize {
        self.index.len()
    }

    #[inline]
    fn index_clone_bytes(&self) -> usize {
        self.index.path_copy_bytes()
    }

    #[inline]
    pub(super) fn get(&self, key: &u64) -> Option<&u64> {
        let pos = self.index.get(key)?;
        self.entries.get(pos)?.as_ref().map(|(_, v)| v)
    }

    #[inline]
    fn update_flat_existing(&mut self, key: u64, val: u64) {
        if self.flat_len <= 8 {
            let n = self.flat_len as usize;
            for pair in &mut self.flat[..n] {
                if pair[0] == key {
                    pair[1] = val;
                    return;
                }
            }
        }
    }

    #[inline]
    fn upsert_flat(&mut self, key: u64, val: u64) {
        if self.flat_len <= 8 {
            let n = self.flat_len as usize;
            for pair in &mut self.flat[..n] {
                if pair[0] == key {
                    pair[1] = val;
                    return;
                }
            }
            if n < 8 {
                self.flat[n] = [key, val];
                self.flat_len = (n + 1) as u64;
            } else {
                self.flat_len = u64::MAX;
            }
        }
    }

    #[inline]
    fn sync_flat(&mut self) {
        let n = self.len();
        if n <= 8 {
            let mut i = 0usize;
            for &(k, v) in self.entries.iter() {
                self.flat[i] = [k, v];
                i += 1;
            }
            self.flat_len = i as u64;
        } else {
            self.flat_len = u64::MAX;
        }
    }

    fn reserve_slots(&mut self, needed: usize, heap_bytes: &mut usize, limit: usize) -> bool {
        if needed <= self.reserved { return true; }
        let Some(stride) = OrderedTable::<u64, u64>::slot_bytes(0) else { return false; };
        let available = limit.saturating_sub(*heap_bytes) / stride;
        if needed - self.reserved > available { return false; }
        let preferred = self.reserved.saturating_mul(2).max(4).max(needed);
        let target = if preferred - self.reserved <= available { preferred } else { needed };
        // PersistentIndex grows incrementally per HAMT node; only budget accounting is needed.
        *heap_bytes += (target - self.reserved) * stride;
        self.reserved = target;
        true
    }

    fn insert_new(&mut self, key: u64, val: u64) {
        let pos = self.entries.len();
        self.index.insert(key, pos);
        self.entries.push(Some((key, val)));
        self.upsert_flat(key, val);
    }

    fn remove(&mut self, key: &u64) -> Option<(u64, usize)> {
        let pos = self.index.remove(key)?;
        self.ordinal_cursor.store(0, Ordering::Relaxed);
        let (_, val) = self.entries.get_mut(pos)?.take()?;
        let compact_work = if self.entries.len() > 64 && self.index.len() < self.entries.len().div_ceil(2) {
            let scanned = self.entries.len();
            let mut new_entries = EntryTree::new();
            let mut new_index = PersistentIndex::new();
            for &(k, v) in self.entries.iter() {
                let new_pos = new_entries.len();
                new_entries.push(Some((k, v)));
                new_index.insert(k, new_pos);
            }
            self.entries = new_entries;
            self.index = new_index;
            self.ordinal_cursor.store(0, Ordering::Relaxed);
            scanned
        } else {
            0
        };
        self.sync_flat();
        Some((val, compact_work))
    }

    fn at(&self, ordinal: usize) -> Option<(&(u64, u64), usize)> {
        if ordinal >= self.len() { return None; }
        if self.len() == self.entries.len() {
            return Some((self.entries.get(ordinal)?.as_ref()?, 1));
        }
        let cursor = unpack_cursor(self.ordinal_cursor.load(Ordering::Relaxed));
        let (rank, start) = if ordinal >= cursor.0 { cursor } else { (0, 0) };
        let (offset, entry) = self.entries.nth_live_from(start, ordinal - rank)?;
        self.ordinal_cursor.store(pack_cursor(ordinal, start + offset), Ordering::Relaxed);
        Some((entry, offset + 1))
    }

    #[inline]
    pub(super) fn iter(&self) -> EntryTreeIter<'_, u64, u64> {
        self.entries.iter()
    }
}

pub(super) enum JitMap {
    Scalar {
        max_len: usize,
        val_shape_id: u32,
        entries: Arc<ScalarTable>,
    },
    ScalarPersistent {
        max_len: usize,
        entries: Arc<PersistentScalarTable>,
    },
    Multi {
        key_slots: usize,
        val_slots: usize,
        max_len: usize,
        val_shape_id: u32,
        entries: Arc<MultiTable>,
    },
    Host {
        shapes: Arc<(celc_mir::sum_layout::ValueShape, celc_mir::sum_layout::ValueShape)>,
        key_slots: usize,
        val_slots: usize,
        max_len: usize,
        entries: Box<celc_mir::ordered_map::OrderedMap>,
    },
}

const _: () = assert!(std::mem::size_of::<JitMap>() <= 48);

impl JitMap {
    pub(super) fn len(&self) -> usize {
        match self {
            Self::Scalar { entries, .. } => entries.len(),
            Self::ScalarPersistent { entries, .. } => entries.len(),
            Self::Multi { entries, .. } => entries.len(),
            Self::Host { entries, .. } => entries.len(),
        }
    }
    #[inline]
    pub(super) fn scalar_header(&self) -> ScalarMapHeader {
        match self {
            Self::Scalar {
                max_len,
                val_shape_id,
                entries,
            } => ScalarMapHeader {
                ptr: entries.flat.as_ptr().cast::<u64>(),
                len: entries.flat_len.min(u32::MAX as u64) as u32,
                writable_cap: if *val_shape_id == u32::MAX
                    && entries.table.is_none()
                    && Arc::strong_count(entries) == 1
                {
                    (*max_len).min(8) as u32
                } else {
                    0
                },
            },
            Self::ScalarPersistent { entries, .. } => ScalarMapHeader {
                ptr: entries.flat.as_ptr().cast::<u64>(),
                len: entries.flat_len.min(u32::MAX as u64) as u32,
                writable_cap: 0,
            },
            Self::Multi { key_slots: 1, val_slots: 2, max_len, entries, .. } if entries.is_flat1x2() => {
                ScalarMapHeader {
                    ptr: entries.flat1x2.as_ptr().cast::<u64>(),
                    len: u32::from(entries.flat1x2_len),
                    writable_cap: if Arc::strong_count(entries) == 1 {
                        (*max_len).min(8) as u32
                    } else {
                        0
                    },
                }
            }
            _ => ScalarMapHeader {
                ptr: std::ptr::null(),
                len: u32::MAX,
                writable_cap: 0,
            },
        }
    }
    pub(super) fn visit_text_key_ordinals(&self, text_offsets: &[usize], mut visit: impl FnMut(u64)) {
        if text_offsets.is_empty() {
            return;
        }
        match self {
            Self::Scalar { entries, .. } => {
                if text_offsets[0] == 0 {
                    for (&k, _) in entries.iter() {
                        visit(k);
                    }
                }
            }
            Self::ScalarPersistent { entries, .. } => {
                if text_offsets[0] == 0 {
                    for &(k, _) in entries.entries.iter() {
                        visit(k);
                    }
                }
            }
            Self::Multi { entries, .. } => {
                if entries.is_flat1x2() {
                    if text_offsets[0] == 0 {
                        let n = entries.flat1x2_len as usize;
                        for row in entries.flat1x2.iter().take(n) {
                            visit(row[0]);
                        }
                    }
                } else {
                    for (k_slots, _) in entries.table.iter() {
                        let ks = k_slots.as_slice();
                        for &off in text_offsets {
                            if let Some(&ord) = ks.get(off) {
                                visit(ord);
                            }
                        }
                    }
                }
            }
            Self::Host { .. } => {}
        }
    }

    pub(super) fn remap_text_key_ordinals(
        &mut self,
        text_offsets: &[usize],
        key_remap: &[u32],
        shrink: bool,
    ) {
        if text_offsets.is_empty() {
            return;
        }
        let map_ord = |old_ord: u64| -> u64 {
            if (old_ord & CONST_MAP_KEY_BIT) != 0 {
                return old_ord;
            }
            key_remap
                .get(old_ord as usize)
                .copied()
                .filter(|&d| d != u32::MAX)
                .map_or(old_ord, u64::from)
        };
        match self {
            Self::Scalar { entries, .. } => {
                if text_offsets[0] != 0 {
                    return;
                }
                let st = Arc::make_mut(entries);
                match &mut st.table {
                    Some(tbl) => {
                        tbl.retain_live();
                        for (k, _) in tbl.iter_mut() {
                            *k = map_ord(*k);
                        }
                        tbl.ordinal_cursor.store(0, Ordering::Relaxed);
                        tbl.index.clear();
                        if shrink && tbl.live_len <= 8 {
                            let mut i = 0usize;
                            for (k, v) in tbl.iter() {
                                st.flat[i] = [*k, *v];
                                i += 1;
                            }
                            st.flat_len = i as u64;
                            st.table = None;
                        } else {
                            if tbl.live_len > 8 {
                                tbl.index.reserve(tbl.live_len);
                                for (pos, (k, _)) in tbl.entries.iter().enumerate() {
                                    tbl.index.insert(*k, pos);
                                }
                            } else if shrink {
                                tbl.index.shrink_to_fit();
                            }
                            if shrink {
                                tbl.entries.shrink_to_fit();
                                tbl.reserved = tbl.entries.len();
                            }
                            st.sync_flat();
                        }
                    }
                    None => {
                        let n = st.flat_len as usize;
                        for pair in &mut st.flat[..n] {
                            pair[0] = map_ord(pair[0]);
                        }
                    }
                }
            }
            Self::ScalarPersistent { entries, .. } => {
                if text_offsets[0] != 0 {
                    return;
                }
                let pst = Arc::make_mut(entries);
                let mut new_entries = EntryTree::new();
                let mut new_index = PersistentIndex::new();
                let mut new_flat = [[0u64; 2]; 8];
                let mut fi = 0usize;
                for &(old_k, v) in pst.entries.iter() {
                    let nk = map_ord(old_k);
                    let pos = new_entries.len();
                    new_entries.push(Some((nk, v)));
                    new_index.insert(nk, pos);
                    if fi < 8 {
                        new_flat[fi] = [nk, v];
                    }
                    fi += 1;
                }
                pst.entries = new_entries;
                pst.index = new_index;
                pst.ordinal_cursor.store(0, Ordering::Relaxed);
                pst.reserved = fi;
                pst.flat = new_flat;
                pst.flat_len = if fi <= 8 { fi as u64 } else { u64::MAX };
            }
            Self::Multi { entries, .. } => {
                let mt = Arc::make_mut(entries);
                if mt.is_flat1x2() {
                    if text_offsets[0] == 0 {
                        let n = mt.flat1x2_len as usize;
                        for row in mt.flat1x2.iter_mut().take(n) {
                            row[0] = map_ord(row[0]);
                        }
                    }
                } else {
                    mt.table.retain_live();
                    for (k_slots, _) in mt.table.iter_mut() {
                        let mut ks: Vec<u64> = k_slots.as_slice().to_vec();
                        for &off in text_offsets {
                            if let Some(slot) = ks.get_mut(off) {
                                *slot = map_ord(*slot);
                            }
                        }
                        *k_slots = SmallSlots::from_slice(&ks);
                    }
                    mt.table.ordinal_cursor.store(0, Ordering::Relaxed);
                    mt.table.index.clear();
                    if mt.table.live_len > 8 {
                        mt.table.index.reserve(mt.table.live_len);
                        for (pos, (k, _)) in mt.table.entries.iter().enumerate() {
                            mt.table.index.insert(k.clone(), pos);
                        }
                    } else if shrink {
                        mt.table.index.shrink_to_fit();
                    }
                    if shrink {
                        mt.table.entries.shrink_to_fit();
                        mt.table.reserved = mt.table.entries.len();
                    }
                }
            }
            Self::Host { .. } => {}
        }
    }

    pub(super) fn materialize_const_key_ordinals(
        &mut self,
        text_offsets: &[usize],
        const_texts: &[String],
        map_strings: &mut FastIndexSet<MapString<'_>>,
    ) {
        if text_offsets.is_empty() || const_texts.is_empty() {
            return;
        }
        let mut map_ord = |old_ord: u64| -> u64 {
            if (old_ord & CONST_MAP_KEY_BIT) == 0 {
                return old_ord;
            }
            let cidx = (old_ord & !CONST_MAP_KEY_BIT) as usize;
            let Some(st) = const_texts.get(cidx) else {
                return old_ord;
            };
            if let Some(pos) = map_strings.get_index_of(st.as_str()) {
                pos as u64
            } else {
                map_strings.insert_full(MapString::Owned(Arc::new(st.clone()))).0 as u64
            }
        };
        match self {
            Self::Scalar { entries, .. } => {
                if text_offsets[0] != 0 {
                    return;
                }
                let has_const = match &entries.table {
                    Some(tbl) => tbl.iter().any(|(k, _)| (*k & CONST_MAP_KEY_BIT) != 0),
                    None => entries.flat[..entries.flat_len as usize]
                        .iter()
                        .any(|pair| (pair[0] & CONST_MAP_KEY_BIT) != 0),
                };
                if !has_const {
                    return;
                }
                let st = Arc::make_mut(entries);
                match &mut st.table {
                    Some(tbl) => {
                        tbl.retain_live();
                        for (k, _) in tbl.iter_mut() {
                            *k = map_ord(*k);
                        }
                        tbl.ordinal_cursor.store(0, Ordering::Relaxed);
                        tbl.index.clear();
                        if tbl.live_len > 8 {
                            tbl.index.reserve(tbl.live_len);
                            for (pos, (k, _)) in tbl.entries.iter().enumerate() {
                                tbl.index.insert(*k, pos);
                            }
                        }
                        st.sync_flat();
                    }
                    None => {
                        let n = st.flat_len as usize;
                        for pair in &mut st.flat[..n] {
                            pair[0] = map_ord(pair[0]);
                        }
                    }
                }
            }
            Self::ScalarPersistent { entries, .. } => {
                if text_offsets[0] != 0
                    || !entries.entries.iter().any(|&(k, _)| (k & CONST_MAP_KEY_BIT) != 0)
                {
                    return;
                }
                let pst = Arc::make_mut(entries);
                let mut new_entries = EntryTree::new();
                let mut new_index = PersistentIndex::new();
                let mut new_flat = [[0u64; 2]; 8];
                let mut fi = 0usize;
                for &(old_k, v) in pst.entries.iter() {
                    let nk = map_ord(old_k);
                    let pos = new_entries.len();
                    new_entries.push(Some((nk, v)));
                    new_index.insert(nk, pos);
                    if fi < 8 {
                        new_flat[fi] = [nk, v];
                    }
                    fi += 1;
                }
                pst.entries = new_entries;
                pst.index = new_index;
                pst.ordinal_cursor.store(0, Ordering::Relaxed);
                pst.reserved = fi;
                pst.flat = new_flat;
                pst.flat_len = if fi <= 8 { fi as u64 } else { u64::MAX };
            }
            Self::Multi { entries, .. } => {
                let has_const = if entries.is_flat1x2() {
                    text_offsets[0] == 0
                        && entries.flat1x2[..entries.flat1x2_len as usize]
                            .iter()
                            .any(|row| (row[0] & CONST_MAP_KEY_BIT) != 0)
                } else {
                    entries.table.iter().any(|(ks, _)| {
                        let sl = ks.as_slice();
                        text_offsets
                            .iter()
                            .any(|&off| sl.get(off).is_some_and(|&w| (w & CONST_MAP_KEY_BIT) != 0))
                    })
                };
                if !has_const {
                    return;
                }
                let mt = Arc::make_mut(entries);
                if mt.is_flat1x2() {
                    let n = mt.flat1x2_len as usize;
                    for row in mt.flat1x2.iter_mut().take(n) {
                        row[0] = map_ord(row[0]);
                    }
                } else {
                    mt.table.retain_live();
                    for (k_slots, _) in mt.table.iter_mut() {
                        let mut ks: Vec<u64> = k_slots.as_slice().to_vec();
                        for &off in text_offsets {
                            if let Some(slot) = ks.get_mut(off) {
                                *slot = map_ord(*slot);
                            }
                        }
                        *k_slots = SmallSlots::from_slice(&ks);
                    }
                    mt.table.ordinal_cursor.store(0, Ordering::Relaxed);
                    mt.table.index.clear();
                    if mt.table.live_len > 8 {
                        mt.table.index.reserve(mt.table.live_len);
                        for (pos, (k, _)) in mt.table.entries.iter().enumerate() {
                            mt.table.index.insert(k.clone(), pos);
                        }
                    }
                }
            }
            Self::Host { .. } => {}
        }
    }

    pub(super) fn shrink_for_hibernate(&mut self) {
        match self {
            Self::Scalar { entries, .. } => {
                let Some(st) = Arc::get_mut(entries) else {
                    return;
                };
                if let Some(tbl) = st.table.as_mut() {
                    tbl.retain_live();
                    tbl.ordinal_cursor.store(0, Ordering::Relaxed);
                    tbl.index.clear();
                    if tbl.live_len <= 8 {
                        let mut i = 0usize;
                        for (k, v) in tbl.iter() {
                            st.flat[i] = [*k, *v];
                            i += 1;
                        }
                        st.flat_len = i as u64;
                        st.flat_reserved = i as u8;
                        st.table = None;
                    } else {
                        tbl.index.reserve(tbl.live_len);
                        for (pos, (k, _)) in tbl.entries.iter().enumerate() {
                            tbl.index.insert(*k, pos);
                        }
                        tbl.index.shrink_to_fit();
                        tbl.entries.shrink_to_fit();
                        tbl.reserved = tbl.entries.len();
                        st.sync_flat();
                    }
                } else {
                    st.flat_reserved = (st.flat_len.min(8)) as u8;
                }
            }
            Self::Multi { entries, .. } => {
                let Some(mt) = Arc::get_mut(entries) else {
                    return;
                };
                if !mt.is_flat1x2() {
                    mt.table.retain_live();
                    mt.table.ordinal_cursor.store(0, Ordering::Relaxed);
                    mt.table.index.clear();
                    if mt.table.live_len > 8 {
                        mt.table.index.reserve(mt.table.live_len);
                        for (pos, (k, _)) in mt.table.entries.iter().enumerate() {
                            mt.table.index.insert(k.clone(), pos);
                        }
                    }
                    mt.table.index.shrink_to_fit();
                    mt.table.entries.shrink_to_fit();
                    mt.table.reserved = mt.table.entries.len();
                    if !mt.val_pool.is_empty() {
                        let live_words = mt.table.live_len.saturating_mul(mt.pooled_val_slots as usize);
                        let mut new_pool = super::arena::ArenaVec::with_capacity_in(live_words, super::arena::Arena);
                        for (_, sv) in mt.table.iter_mut() {
                            if let SmallSlots::Pooled { off, len } = sv {
                                let st = *off as usize;
                                let new_off = new_pool.len() as u32;
                                new_pool.extend_from_slice(&mt.val_pool[st..st + (*len as usize)]);
                                *off = new_off;
                            }
                        }
                        new_pool.shrink_to_fit();
                        mt.val_pool = new_pool;
                    } else {
                        mt.val_pool.shrink_to_fit();
                    }
                }
            }
            Self::ScalarPersistent { .. } | Self::Host { .. } => {}
        }
    }

    pub(super) fn is_unique(&self) -> bool {
        match self {
            Self::Scalar { entries, .. } => Arc::strong_count(entries) == 1,
            Self::ScalarPersistent { entries, .. } => Arc::strong_count(entries) == 1,
            Self::Multi { entries, .. } => Arc::strong_count(entries) == 1,
            Self::Host { .. } => false,
        }
    }
    pub(super) fn val_shape_id(&self) -> u32 {
        match self {
            Self::Scalar { val_shape_id, .. } | Self::Multi { val_shape_id, .. } => *val_shape_id,
            Self::ScalarPersistent { .. } | Self::Host { .. } => u32::MAX,
        }
    }
    pub(super) fn shallow_clone(&self) -> Self {
        match self {
            Self::Scalar { max_len, val_shape_id, entries } => Self::Scalar {
                max_len: *max_len,
                val_shape_id: *val_shape_id,
                entries: Arc::clone(entries),
            },
            Self::ScalarPersistent { max_len, entries } => Self::ScalarPersistent {
                max_len: *max_len,
                entries: Arc::clone(entries),
            },
            Self::Multi { key_slots, val_slots, max_len, val_shape_id, entries } => Self::Multi {
                key_slots: *key_slots,
                val_slots: *val_slots,
                max_len: *max_len,
                val_shape_id: *val_shape_id,
                entries: Arc::clone(entries),
            },
            Self::Host { shapes, key_slots, val_slots, max_len, entries } => Self::Host {
                shapes: Arc::clone(shapes),
                key_slots: *key_slots,
                val_slots: *val_slots,
                max_len: *max_len,
                entries: entries.clone(),
            },
        }
    }
    pub(super) fn clone_map(&self) -> Self {
        match self {
            Self::Scalar { max_len, val_shape_id, entries } => Self::Scalar {
                max_len: *max_len,
                val_shape_id: *val_shape_id,
                entries: Arc::new((**entries).clone()),
            },
            Self::ScalarPersistent { max_len, entries } => Self::ScalarPersistent {
                max_len: *max_len,
                entries: Arc::new((**entries).clone()),
            },
            Self::Multi { key_slots, val_slots, max_len, val_shape_id, entries } => Self::Multi {
                key_slots: *key_slots,
                val_slots: *val_slots,
                max_len: *max_len,
                val_shape_id: *val_shape_id,
                entries: Arc::new((**entries).clone()),
            },
            Self::Host { .. } => unreachable!("Host maps must be materialized via materialize_host"),
        }
    }
    pub(super) fn estimated_bytes(&self) -> usize {
        match self {
            Self::Scalar { entries, .. } => entries.estimated_bytes(),
            Self::ScalarPersistent { entries, .. } => entries.reserved.saturating_mul(OrderedTable::<u64,u64>::slot_bytes(0).unwrap()),
            Self::Multi { key_slots, val_slots, entries, .. } => {
                if entries.is_flat1x2() {
                    entries.len().saturating_mul(24)
                } else {
                    let words = key_slots.saturating_mul(2).saturating_add(*val_slots);
                    let stride = OrderedTable::<Vec<u64>, Vec<u64>>::slot_bytes(words).unwrap_or(usize::MAX);
                    entries.table.reserved.saturating_mul(stride)
                }
            }
            Self::Host { key_slots, val_slots, entries, .. } => {
                if *key_slots == 1 && *val_slots == 1 {
                    entries.len().saturating_mul(OrderedTable::<u64, u64>::slot_bytes(0).unwrap())
                } else {
                    let words = key_slots.saturating_mul(2).saturating_add(*val_slots);
                    let stride = OrderedTable::<Vec<u64>, Vec<u64>>::slot_bytes(words).unwrap_or(usize::MAX);
                    entries.len().saturating_mul(stride)
                }
            }
        }
    }
}

fn materialize_host(ctx: &mut JitContext, idx: usize) -> Option<JitMap> {
    let (shapes, key_slots, val_slots, max_len, entries) = match ctx.maps.get(idx)? {
        JitMap::Host { shapes, key_slots, val_slots, max_len, entries } => (
            Arc::clone(shapes),
            *key_slots,
            *val_slots,
            *max_len,
            entries.clone(),
        ),
        _ => return None,
    };
    super::materialize_host_map(ctx, &shapes.0, &shapes.1, key_slots, val_slots, max_len, &entries)
}

#[inline]
pub(super) fn ensure_native_map(ctx: &mut JitContext, idx: usize) -> bool {
    if matches!(ctx.maps.get(idx), Some(JitMap::Host { .. })) {
        let Some(native) = materialize_host(ctx, idx) else {
            if ctx.fault == 0 {
                ctx.fault = FAULT_INVALID_VALUE;
            }
            return false;
        };
        ctx.maps[idx] = native;
        ctx.sync_map_header(idx);
    }
    true
}

/// Load one insertion-ordered entry for MIR Map ordinal traversal. The key
/// occupies the first slot; String keys need a new independently mutable text.
pub(super) extern "C" fn jit_map_at(ctx: *mut JitContext, handle: u64, index: u64, text_key: u8) {
    let ctx = unsafe { &mut *ctx };
    let mut load = || -> Option<()> {
        let handle_idx = usize::try_from(handle).ok()?;
        let index = usize::try_from(index).ok()?;
        if !ensure_native_map(ctx, handle_idx) {
            return None;
        }
        let (cost, k_len, v_len, demote_shape_id) = match ctx.maps.get(handle_idx)? {
            JitMap::Scalar { val_shape_id, entries, .. } => {
                let ((key, value), cost) = entries.at(index)?;
                ctx.vec_tmp[..2].copy_from_slice(&[key, value]);
                let demote = if *val_shape_id != u32::MAX && Arc::strong_count(entries) > 1 {
                    *val_shape_id
                } else {
                    u32::MAX
                };
                (cost, 1usize, 1usize, demote)
            }
            JitMap::ScalarPersistent { entries, .. } => {
                let (&(key, value), cost) = entries.at(index)?;
                ctx.vec_tmp[..2].copy_from_slice(&[key, value]);
                (cost, 1usize, 1usize, u32::MAX)
            }
            JitMap::Multi { val_shape_id, entries, .. } => {
                let ((key, value), cost) = entries.at(index)?;
                let kl = key.len();
                let vl = value.len();
                let total = kl.checked_add(vl)?;
                let dst = ctx.vec_tmp.get_mut(..total)?;
                dst[..kl].copy_from_slice(key);
                dst[kl..].copy_from_slice(value);
                let demote = if *val_shape_id != u32::MAX && Arc::strong_count(entries) > 1 {
                    *val_shape_id
                } else {
                    u32::MAX
                };
                (cost, kl, vl, demote)
            }
            JitMap::Host { .. } => unreachable!(),
        };
        if demote_shape_id != u32::MAX {
            super::demote_shared_child_caps_vec_tmp(ctx, demote_shape_id, k_len..k_len + v_len);
        }
        ctx.slice_fuel = ctx.slice_fuel.saturating_sub(cost as i64);
        if ctx.slice_fuel < 0 && super::jit_safepoint(ctx) != 0 {
            return None;
        }
        if text_key != 0 {
            let raw_id = ctx.vec_tmp[0];
            if (raw_id & CONST_MAP_KEY_BIT) != 0 {
                let cidx = (raw_id & !CONST_MAP_KEY_BIT) as usize;
                let pool = unsafe { ctx.const_texts.as_ref()? };
                if cidx >= pool.len() {
                    return None;
                }
                ctx.vec_tmp[0] = CONST_TEXT_TAG | (cidx as u64);
            } else {
                let id = usize::try_from(raw_id).ok()?;
                match ctx.map_strings.get_index(id)? {
                    MapString::Const(_, const_handle) => {
                        ctx.vec_tmp[0] = *const_handle;
                    }
                    MapString::Owned(arc) => {
                        let cow = if arc.len() <= super::text::INLINE_TEXT_CAP {
                            super::text::CowText::from_inline_str(arc.as_str())
                        } else {
                            super::text::CowText::Shared {
                                arc: Arc::clone(arc),
                                start: 0,
                                end: arc.len() as u32,
                            }
                        };
                        if !check_mem(ctx, size_of::<super::text::CowText>()) { return None; }
                        let new_h = ctx.texts.push_cow_handle(cow);
                        ctx.set_cached_text_map_ord(new_h as usize, id as u64);
                        ctx.vec_tmp[0] = new_h;
                    }
                }
            }
        }
        Some(())
    };
    if load().is_none() && ctx.fault == 0 { ctx.fault = FAULT_BOUNDS; }
}

pub(super) fn check_mem(ctx: &mut JitContext, extra_bytes: usize) -> bool {
    if ctx.max_memory_bytes == usize::MAX {
        ctx.heap_bytes = ctx.heap_bytes.saturating_add(extra_bytes);
        return true;
    }
    ctx.sync_pure_heap_bytes();
    let Some(next) = ctx.heap_bytes.checked_add(extra_bytes).filter(|&n| n <= ctx.max_memory_bytes) else {
        ctx.fault = FAULT_MEMORY;
        return false;
    };
    ctx.heap_bytes = next;
    true
}

pub(super) enum KeySource<'a> {
    Host(&'a str),
    Text(u64),
}

/// Resolve any `Map<String, _>` key ordinal (`CONST_MAP_KEY_BIT` or dynamic `map_strings` index) to `&str`.
#[inline]
pub(in crate::cranelift_jit) fn resolve_map_key_str<'a>(
    ctx: &'a JitContext<'_>,
    raw_id: u64,
) -> Option<&'a str> {
    if (raw_id & CONST_MAP_KEY_BIT) != 0 {
        let cidx = (raw_id & !CONST_MAP_KEY_BIT) as usize;
        let pool = unsafe { ctx.const_texts.as_ref()? };
        pool.get(cidx).map(String::as_str)
    } else {
        let id = usize::try_from(raw_id).ok()?;
        ctx.map_strings.get_index(id).map(MapString::as_str)
    }
}

/// Non-inserting lookup of an existing `Map<String, _>` key ordinal for `text_handle`.
/// Returns `None` on invalid handle (setting `ctx.fault`), `Some(None)` when absent, or `Some(Some(id))`.
#[inline]
fn lookup_existing_text_key_id(ctx: &mut JitContext<'_>, text_handle: u64) -> Option<Option<u64>> {
    if (text_handle & CONST_TEXT_TAG) != 0 {
        if ctx.const_texts.is_null() {
            ctx.fault = FAULT_INVALID_VALUE;
            return None;
        }
        let idx = (text_handle & !CONST_TEXT_TAG) as usize;
        let pool = unsafe { &*ctx.const_texts };
        if idx >= pool.len() {
            ctx.fault = FAULT_INVALID_VALUE;
            return None;
        }
        if !ctx.const_text_index.is_null() {
            return Some(Some(CONST_MAP_KEY_BIT | (idx as u64)));
        }
        let s = pool[idx].as_str();
        return Some(ctx.map_strings.get_index_of(s).map(|i| i as u64));
    }
    if (text_handle & super::text::BORROWED_TEXT_TAG) == 0 {
        if text_handle == ctx.text_fast_handle {
            ctx.sync_text_fast();
        }
        let idx = text_handle as usize;
        if idx < ctx.texts.len() {
            if let Some(cached) = ctx.get_cached_text_map_ord(idx) {
                return Some(Some(cached));
            }
        } else {
            ctx.fault = FAULT_INVALID_VALUE;
            return None;
        }
    }
    let Some(key_str) = super::text::resolve_str(ctx, text_handle) else {
        ctx.fault = FAULT_INVALID_VALUE;
        return None;
    };
    let found = lookup_existing_str_key_id(ctx, key_str);
    if let Some(ord) = found {
        if (text_handle & super::text::BORROWED_TEXT_TAG) == 0 {
            ctx.set_cached_text_map_ord(text_handle as usize, ord);
        }
    }
    Some(found)
}

#[inline(always)]
fn lookup_existing_str_key_id(ctx: &JitContext<'_>, key_str: &str) -> Option<u64> {
    if !ctx.const_text_index.is_null()
        && (ctx.const_text_len_mask & (1u64 << key_str.len().min(63))) != 0
    {
        let cset = unsafe { &*ctx.const_text_index };
        if let Some(cidx) = cset.get_index_of(key_str) {
            return Some(CONST_MAP_KEY_BIT | (cidx as u64));
        }
    }
    ctx.map_strings.get_index_of(key_str).map(|i| i as u64)
}

pub(super) fn string_key_id<'a>(ctx: &mut JitContext<'a>, source: KeySource<'_>, insert: bool) -> Option<u64> {
    let mut const_ref: Option<(&'a str, u64)> = None;
    let mut plain_text_idx: Option<usize> = None;
    let key: &str = match source {
        KeySource::Host(s) => s,
        KeySource::Text(handle) if (handle & CONST_TEXT_TAG) != 0 => {
            if ctx.const_texts.is_null() {
                ctx.fault = FAULT_INVALID_VALUE;
                return None;
            }
            let idx = (handle & !CONST_TEXT_TAG) as usize;
            let pool: &'a Vec<String> = unsafe { &*ctx.const_texts };
            let Some(s) = pool.get(idx) else {
                ctx.fault = FAULT_INVALID_VALUE;
                return None;
            };
            if !ctx.const_text_index.is_null() {
                return Some(CONST_MAP_KEY_BIT | (idx as u64));
            }
            const_ref = Some((s.as_str(), handle));
            s.as_str()
        }
        KeySource::Text(handle) if (handle & super::text::BORROWED_TEXT_TAG) != 0 => {
            let bidx = (handle & !super::text::BORROWED_TEXT_TAG) as usize;
            let Some(&super::BorrowedText { ptr, len }) = ctx.borrowed_texts.get(..ctx.borrowed_texts_len).and_then(|s| s.get(bidx)) else {
                ctx.fault = FAULT_INVALID_VALUE;
                return None;
            };
            if len == 0 {
                ""
            } else {
                unsafe { std::str::from_utf8_unchecked(std::slice::from_raw_parts(ptr, len)) }
            }
        }
        KeySource::Text(handle) => {
            if handle == ctx.text_fast_handle {
                ctx.sync_text_fast();
            }
            let h_idx = handle as usize;
            if h_idx < ctx.texts.len() {
                if let Some(cached) = ctx.get_cached_text_map_ord(h_idx) {
                    return Some(cached);
                }
            } else {
                ctx.fault = FAULT_INVALID_VALUE;
                return None;
            }
            plain_text_idx = Some(h_idx);
            match ctx.texts.get(h_idx) {
                Some(s) => s,
                None => { ctx.fault = FAULT_INVALID_VALUE; return None; }
            }
        }
    };
    if !ctx.const_text_index.is_null()
        && (ctx.const_text_len_mask & (1u64 << key.len().min(63))) != 0
    {
        let cset = unsafe { &*ctx.const_text_index };
        if let Some(cidx) = cset.get_index_of(key) {
            let ord = CONST_MAP_KEY_BIT | (cidx as u64);
            if let Some(h_idx) = plain_text_idx {
                ctx.set_cached_text_map_ord(h_idx, ord);
            }
            return Some(ord);
        }
    }
    if let Some(index) = ctx.map_strings.get_index_of(key) {
        let ord = index as u64;
        if let Some(h_idx) = plain_text_idx {
            ctx.set_cached_text_map_ord(h_idx, ord);
        }
        return Some(ord);
    }
    if !insert {
        return Some(u64::MAX);
    }
    // Charge one byte buffer (only for owned keys) and a conservative allowance
    // for the dense entry, cached hash, bucket index and spare capacity.
    const METADATA: usize = 2 * (size_of::<MapString<'static>>() + 2 * size_of::<usize>());
    let available = ctx.max_memory_bytes.saturating_sub(ctx.heap_bytes);
    let entry = if let Some((s, handle)) = const_ref {
        if METADATA > available {
            ctx.fault = FAULT_MEMORY;
            return None;
        }
        ctx.heap_bytes += METADATA;
        MapString::Const(s, handle)
    } else {
        let key_len = key.len();
        let bytes = key_len.saturating_add(METADATA);
        if bytes > available {
            ctx.fault = FAULT_MEMORY;
            return None;
        }
        ctx.heap_bytes += bytes;
        let arc = if let Some(h_idx) = plain_text_idx.filter(|_| key_len > super::text::INLINE_TEXT_CAP) {
            ctx.texts.share_slot(h_idx)?
        } else {
            Arc::new(key.to_owned())
        };
        MapString::Owned(arc)
    };
    let ord = ctx.map_strings.insert_full(entry).0 as u64;
    if let Some(h_idx) = plain_text_idx {
        ctx.set_cached_text_map_ord(h_idx, ord);
    }
    Some(ord)
}

pub(in crate::cranelift_jit) fn take_map_strings_static(
    set: &mut FastIndexSet<MapString<'_>>,
) -> FastIndexSet<MapString<'static>> {
    let taken = std::mem::take(set);
    if !taken.iter().any(|m| matches!(m, MapString::Const(..))) {
        // SAFETY: Every element in `taken` is `MapString::Owned(Box<str>)`, which holds no `'a` reference.
        return unsafe {
            std::mem::transmute::<FastIndexSet<MapString<'_>>, FastIndexSet<MapString<'static>>>(taken)
        };
    }
    let mut out = FastIndexSet::with_capacity_and_hasher(taken.len(), Default::default());
    for item in taken {
        match item {
            MapString::Const(s, _) => {
                out.insert(MapString::Owned(Arc::new(s.to_owned())));
            }
            MapString::Owned(b) => {
                out.insert(MapString::Owned(b));
            }
        }
    }
    out
}

pub(in crate::cranelift_jit) fn put_map_strings_from_static<'a>(
    dst: &mut FastIndexSet<MapString<'a>>,
    src: &mut FastIndexSet<MapString<'static>>,
) {
    let taken = std::mem::take(src);
    // SAFETY: `'static` outlives any `'a` (`MapString<'static>` -> `MapString<'a>` covariance).
    *dst = unsafe {
        std::mem::transmute::<FastIndexSet<MapString<'static>>, FastIndexSet<MapString<'a>>>(taken)
    };
}

pub(in crate::cranelift_jit) type FastIndexSet<T> =
    indexmap::IndexSet<T, celc_mir::const_table::FastBuildHasher>;

pub(super) const KEY_CACHE_SIZE: usize = 8;

pub(super) extern "C" fn jit_map_key_to_text(ctx: *mut JitContext, id: u64) -> u64 {
    let ctx = unsafe { &mut *ctx };
    if (id & CONST_MAP_KEY_BIT) != 0 {
        let cidx = (id & !CONST_MAP_KEY_BIT) as usize;
        let Some(pool) = (unsafe { ctx.const_texts.as_ref() }) else {
            ctx.fault = FAULT_INVALID_VALUE;
            return 0;
        };
        if cidx >= pool.len() {
            ctx.fault = FAULT_INVALID_VALUE;
            return 0;
        }
        return CONST_TEXT_TAG | (cidx as u64);
    }
    let Some(idx) = usize::try_from(id).ok() else {
        ctx.fault = FAULT_INVALID_VALUE;
        return 0;
    };
    match ctx.map_strings.get_index(idx) {
        Some(MapString::Const(_, const_handle)) => *const_handle,
        Some(MapString::Owned(arc)) => {
            let cow = if arc.len() <= super::text::INLINE_TEXT_CAP {
                super::text::CowText::from_inline_str(arc.as_str())
            } else {
                super::text::CowText::Shared {
                    arc: Arc::clone(arc),
                    start: 0,
                    end: arc.len() as u32,
                }
            };
            if !check_mem(ctx, size_of::<super::text::CowText>()) {
                return 0;
            }
            let handle = ctx.texts.push_cow_handle(cow);
            ctx.set_cached_text_map_ord(handle as usize, id);
            handle
        }
        None => {
            ctx.fault = FAULT_INVALID_VALUE;
            0
        }
    }
}

pub(super) extern "C" fn jit_map_string_key(ctx: *mut JitContext, text: u64, insert: u8) -> u64 {
    let ctx = unsafe { &mut *ctx };
    if (text & CONST_TEXT_TAG) != 0 && !ctx.const_text_index.is_null() {
        let idx = (text & !CONST_TEXT_TAG) as usize;
        let Some(pool) = (unsafe { ctx.const_texts.as_ref() }) else {
            ctx.fault = FAULT_INVALID_VALUE;
            return 0;
        };
        if idx >= pool.len() {
            ctx.fault = FAULT_INVALID_VALUE;
            return 0;
        }
        return CONST_MAP_KEY_BIT | (idx as u64);
    }
    if text == ctx.text_fast_handle {
        ctx.sync_text_fast();
    }
    let is_plain_text = (text & (CONST_TEXT_TAG | super::text::BORROWED_TEXT_TAG)) == 0;
    if is_plain_text {
        let tidx = text as usize;
        if tidx < ctx.texts.len() {
            if let Some(cached) = ctx.get_cached_text_map_ord(tidx) {
                return cached;
            }
        }
    }
    let index = text as usize % KEY_CACHE_SIZE;
    if let Some((source, interned)) = ctx.string_key_cache[index] {
        if source == text {
            return interned;
        }
    }
    let Some(handle) = string_key_id(ctx, KeySource::Text(text), insert != 0) else { return 0; };
    if handle != u64::MAX {
        if is_plain_text {
            ctx.set_cached_text_map_ord(text as usize, handle);
        }
        ctx.string_key_cache[index] = Some((text, handle));
        ctx.string_key_cache_dirty = true;
    }
    handle
}

pub(super) extern "C" fn jit_map_new(
    ctx: *mut JitContext,
    key_slots: u32,
    val_slots: u32,
    max_len: u64,
    val_shape_id: u32,
) -> u64 {
    let ctx = unsafe { &mut *ctx };
    let map = if key_slots == 1 && val_slots == 1 {
        JitMap::Scalar {
            max_len: max_len as usize,
            val_shape_id,
            entries: Arc::new(ScalarTable::new()),
        }
    } else {
        let is_1x2 = key_slots == 1 && val_slots == 2;
        let entries = if let Some(mut recycled) = ctx.recycled_multi_map.take() {
            if let Some(mt) = Arc::get_mut(&mut recycled) {
                mt.set_mode(is_1x2);
            }
            recycled
        } else if is_1x2 {
            Arc::new(MultiTable::new_flat1x2())
        } else {
            Arc::new(MultiTable::new_general())
        };
        JitMap::Multi {
            key_slots: key_slots as usize,
            val_slots: val_slots as usize,
            max_len: max_len as usize,
            val_shape_id,
            entries,
        }
    };
    ctx.push_map(map)
}

#[allow(dead_code)]
pub(super) fn budgeted_clone_shallow(ctx: &mut JitContext, idx: usize) -> Option<JitMap> {
    let Some(map) = ctx.maps.get(idx) else { ctx.fault = FAULT_INVALID_VALUE; return None; };
    if matches!(map, JitMap::Host { .. }) {
        return materialize_host(ctx, idx);
    }
    let bytes = map.estimated_bytes();
    if !check_mem(ctx, bytes) { return None; }
    Some(ctx.maps[idx].clone_map())
}

pub(super) fn budgeted_clone(ctx: &mut JitContext, idx: usize) -> Option<JitMap> {
    let Some(map) = ctx.maps.get(idx) else { ctx.fault = FAULT_INVALID_VALUE; return None; };
    if matches!(map, JitMap::Host { .. }) {
        // materialize_host already encodes fresh owned handles for every value.
        return materialize_host(ctx, idx);
    }
    let val_shape_id = map.val_shape_id();
    let bytes = map.estimated_bytes();
    if !check_mem(ctx, bytes) { return None; }
    let mut cloned = ctx.maps[idx].clone_map();
    if val_shape_id != u32::MAX && !super::deep_clone_map_values(ctx, val_shape_id, &mut cloned) {
        return None;
    }
    Some(cloned)
}

fn ensure_writable(ctx: &mut JitContext, idx: usize, moved: u8) -> Option<usize> {
    if moved != 0 {
        let Some(map) = ctx.maps.get(idx) else {
            ctx.fault = FAULT_INVALID_VALUE;
            return None;
        };
        if !map.is_unique() {
            let mut detached = budgeted_clone(ctx, idx)?;
            if let JitMap::Scalar { entries, .. } = &mut detached {
                if let Some(st) = Arc::get_mut(entries) {
                    st.cow_detaches = st.cow_detaches.saturating_add(1);
                }
            }
            ctx.maps[idx] = detached;
            ctx.sync_map_header(idx);
        }
        Some(idx)
    } else {
        let cloned = budgeted_clone(ctx, idx)?;
        let new_id = ctx.push_map(cloned) as usize;
        Some(new_id)
    }
}

fn promote_scalar_to_persistent(ctx: &mut JitContext, idx: usize) {
    let should_promote = matches!(
        ctx.maps.get(idx),
        Some(JitMap::Scalar { val_shape_id: u32::MAX, entries, .. })
            if entries.raw_entries_len() > RADIX_SIZE && Arc::strong_count(entries) == 1
    );
    if !should_promote {
        return;
    }
    let placeholder = JitMap::ScalarPersistent {
        max_len: 0,
        entries: Arc::new(PersistentScalarTable {
            entries: EntryTree::new(),
            index: PersistentIndex::new(),
            ordinal_cursor: AtomicU64::new(0),
            reserved: 0,
            flat: [[0; 2]; 8],
            flat_len: 0,
        }),
    };
    let old = std::mem::replace(&mut ctx.maps[idx], placeholder);
    let JitMap::Scalar { max_len, entries, .. } = old else {
        ctx.maps[idx] = old;
        ctx.fault = FAULT_INVALID_VALUE;
        return;
    };
    let st = Arc::try_unwrap(entries).unwrap_or_else(|a| (*a).clone());
    ctx.maps[idx] = JitMap::ScalarPersistent {
        max_len,
        entries: Arc::new(PersistentScalarTable::from_scalar_table(st)),
    };
    ctx.sync_map_header(idx);
}

pub(super) extern "C" fn jit_map_clone(ctx: *mut JitContext, handle: u64) -> u64 {
    let ctx = unsafe { &mut *ctx };
    let idx = handle as usize;
    if !ensure_native_map(ctx, idx) {
        return 0;
    }
    let should_eager_promote = matches!(
        ctx.maps.get(idx),
        Some(JitMap::Scalar { val_shape_id: u32::MAX, entries, .. })
            if entries.raw_entries_len() > RADIX_SIZE && entries.cow_detaches >= 1
    );
    if should_eager_promote {
        promote_scalar_to_persistent(ctx, idx);
    }
    let Some(cloned) = ctx.maps.get(idx).map(JitMap::shallow_clone) else {
        ctx.fault = FAULT_INVALID_VALUE;
        return 0;
    };
    if let Some(hdr) = ctx.map_scalar_headers.get_mut(idx) {
        hdr.writable_cap = 0;
    }
    ctx.push_map(cloned)
}

pub(super) extern "C" fn jit_map_len(ctx: *mut JitContext, handle: u64) -> u64 {
    let ctx = unsafe { &*ctx };
    ctx.maps.get(handle as usize).map_or(0, |m| m.len() as u64)
}

pub(super) extern "C" fn jit_map_put1(
    ctx: *mut JitContext,
    handle: u64,
    key: u64,
    val: u64,
    moved: u8,
) -> u64 {
    let ctx = unsafe { &mut *ctx };
    let idx = handle as usize;
    if moved == 0 {
        promote_scalar_to_persistent(ctx, idx);
    }
    if let Some(JitMap::ScalarPersistent { max_len, entries }) = ctx.maps.get(idx) {
        let max_len = *max_len;
        let outer_unique = moved != 0 && Arc::strong_count(entries) == 1;
        if let Some(pos) = entries.index.get(&key) {
            if ctx.max_memory_bytes != usize::MAX {
                let extra_bytes = if outer_unique {
                    if entries.entries.is_path_unique(pos) { 0 } else { entries.entries.path_copy_bytes() }
                } else {
                    size_of::<PersistentScalarTable>() + entries.entries.path_copy_bytes()
                };
                if extra_bytes > 0 && !check_mem(ctx, extra_bytes) {
                    return 0;
                }
            }
            if outer_unique {
                let JitMap::ScalarPersistent { entries, .. } = &mut ctx.maps[idx] else { ctx.fault = FAULT_INVALID_VALUE; return 0; };
                let Some(st) = Arc::get_mut(entries) else { ctx.fault = FAULT_INVALID_VALUE; return 0; };
                st.entries.set_value(pos, val);
                st.update_flat_existing(key, val);
                ctx.sync_map_header(idx);
                return idx as u64;
            }
            let JitMap::ScalarPersistent { entries, .. } = &ctx.maps[idx] else { ctx.fault = FAULT_INVALID_VALUE; return 0; };
            let mut new_st = (**entries).clone();
            new_st.entries.set_value(pos, val);
            new_st.update_flat_existing(key, val);
            let new_arc = Arc::new(new_st);
            if moved != 0 {
                let JitMap::ScalarPersistent { entries, .. } = &mut ctx.maps[idx] else { ctx.fault = FAULT_INVALID_VALUE; return 0; };
                *entries = new_arc;
                ctx.sync_map_header(idx);
                return idx as u64;
            }
            return ctx.push_map(JitMap::ScalarPersistent { max_len, entries: new_arc });
        }
        // New key in ScalarPersistent
        if entries.len() >= max_len {
            ctx.fault = FAULT_INVALID_VALUE;
            return 0;
        }
        if ctx.max_memory_bytes != usize::MAX {
            let next_pos = entries.entries.len();
            let index_shared = !outer_unique || Arc::strong_count(&entries.index.root) > 1;
            let entries_shared = !outer_unique || !entries.entries.is_path_unique(next_pos);
            let mut detach_bytes = if outer_unique { 0 } else { size_of::<PersistentScalarTable>() };
            if index_shared {
                detach_bytes = detach_bytes.saturating_add(entries.index_clone_bytes());
            }
            if entries_shared {
                detach_bytes = detach_bytes.saturating_add(entries.entries.path_copy_bytes());
            }
            if detach_bytes > 0 && !check_mem(ctx, detach_bytes) {
                return 0;
            }
        }
        if outer_unique {
            let JitMap::ScalarPersistent { entries, .. } = &mut ctx.maps[idx] else { ctx.fault = FAULT_INVALID_VALUE; return 0; };
            let Some(st) = Arc::get_mut(entries) else { ctx.fault = FAULT_INVALID_VALUE; return 0; };
            if st.entries.len() == st.reserved {
                let next_len = st.entries.len() + 1;
                if !st.reserve_slots(next_len, &mut ctx.heap_bytes, ctx.max_memory_bytes) {
                    ctx.fault = FAULT_MEMORY;
                    return 0;
                }
            }
            st.insert_new(key, val);
            ctx.sync_map_header(idx);
            return idx as u64;
        }
        let JitMap::ScalarPersistent { entries, .. } = &ctx.maps[idx] else { ctx.fault = FAULT_INVALID_VALUE; return 0; };
        let mut new_st = (**entries).clone();
        if new_st.entries.len() == new_st.reserved {
            let next_len = new_st.entries.len() + 1;
            if !new_st.reserve_slots(next_len, &mut ctx.heap_bytes, ctx.max_memory_bytes) {
                ctx.fault = FAULT_MEMORY;
                return 0;
            }
        }
        new_st.insert_new(key, val);
        let new_arc = Arc::new(new_st);
        if moved != 0 {
            let JitMap::ScalarPersistent { entries, .. } = &mut ctx.maps[idx] else { ctx.fault = FAULT_INVALID_VALUE; return 0; };
            *entries = new_arc;
            ctx.sync_map_header(idx);
            return idx as u64;
        }
        return ctx.push_map(JitMap::ScalarPersistent { max_len, entries: new_arc });
    }
    let Some(target_idx) = ensure_writable(ctx, idx, moved) else { return 0; };
    match &mut ctx.maps[target_idx] {
        JitMap::Scalar { max_len, entries, .. } => {
            let max_l = *max_len;
            let Some(entries) = Arc::get_mut(entries) else { ctx.fault = FAULT_INVALID_VALUE; return 0; };
            match entries.try_put_checked(key, val, max_l, &mut ctx.heap_bytes, ctx.max_memory_bytes) {
                Ok(sync_hdr) => {
                    if sync_hdr {
                        ctx.sync_map_header(target_idx);
                    }
                    target_idx as u64
                }
                Err(fault) => {
                    ctx.fault = fault;
                    0
                }
            }
        }
        JitMap::ScalarPersistent { .. } | JitMap::Multi { .. } | JitMap::Host { .. } => {
            ctx.fault = FAULT_INVALID_VALUE;
            0
        }
    }
}

pub(super) extern "C" fn jit_map_get1(ctx: *mut JitContext, handle: u64, key: u64) -> u8 {
    let ctx = unsafe { &mut *ctx };
    let idx = handle as usize;
    if !ensure_native_map(ctx, idx) {
        return 0;
    }
    let mut demote = u32::MAX;
    let found = match ctx.maps.get(idx) {
        Some(JitMap::Scalar { val_shape_id, entries, .. }) => {
            if *val_shape_id != u32::MAX && Arc::strong_count(entries) > 1 {
                demote = *val_shape_id;
            }
            entries.get(&key).copied()
        }
        Some(JitMap::ScalarPersistent { entries, .. }) => entries.get(&key).copied(),
        _ => {
            ctx.fault = FAULT_INVALID_VALUE;
            return 0;
        }
    };
    match found {
        Some(v) => {
            if demote != u32::MAX {
                super::demote_shared_child_caps(ctx, demote, &[v]);
            }
            ctx.wide_tmp[0] = v;
            1
        }
        None => {
            ctx.wide_tmp[0] = 0;
            0
        }
    }
}

pub(super) extern "C" fn jit_map_get_text1(ctx: *mut JitContext, handle: u64, text_handle: u64) -> u8 {
    let ctx = unsafe { &mut *ctx };
    let idx = handle as usize;
    if !ensure_native_map(ctx, idx) {
        return 0;
    }
    if (text_handle & CONST_TEXT_TAG) != 0 && !ctx.const_text_index.is_null() {
        let cidx = (text_handle & !CONST_TEXT_TAG) as usize;
        let Some(pool) = (unsafe { ctx.const_texts.as_ref() }) else {
            ctx.fault = FAULT_INVALID_VALUE;
            return 0;
        };
        if cidx >= pool.len() {
            ctx.fault = FAULT_INVALID_VALUE;
            return 0;
        }
        let key_id = CONST_MAP_KEY_BIT | (cidx as u64);
        let mut demote = u32::MAX;
        let hit = match ctx.maps.get(idx) {
            Some(JitMap::Scalar { val_shape_id, entries, .. }) => {
                if *val_shape_id != u32::MAX && Arc::strong_count(entries) > 1 {
                    demote = *val_shape_id;
                }
                entries.get(&key_id).copied()
            }
            Some(JitMap::ScalarPersistent { entries, .. }) => entries.get(&key_id).copied(),
            _ => {
                ctx.fault = FAULT_INVALID_VALUE;
                return 0;
            }
        };
        return match hit {
            Some(v) => {
                if demote != u32::MAX {
                    super::demote_shared_child_caps(ctx, demote, &[v]);
                }
                ctx.wide_tmp[0] = v;
                1
            }
            None => {
                ctx.wide_tmp[0] = 0;
                0
            }
        };
    }
    if text_handle == ctx.text_fast_handle {
        ctx.sync_text_fast();
    }
    let c_idx = text_handle as usize % KEY_CACHE_SIZE;
    let cached_key_id = ctx.string_key_cache[c_idx]
        .filter(|&(src, _)| src == text_handle)
        .map(|(_, id)| id);
    let mut new_cache_entry: Option<(u64, u64)> = None;
    match ctx.maps.get(idx) {
        Some(JitMap::Scalar { .. }) => {
            let key_id = match cached_key_id {
                Some(id) => id,
                None => match lookup_existing_text_key_id(ctx, text_handle) {
                    None => return 0,
                    Some(None) => {
                        ctx.wide_tmp[0] = 0;
                        return 0;
                    }
                    Some(Some(id_u64)) => {
                        new_cache_entry = Some((text_handle, id_u64));
                        id_u64
                    }
                },
            };
            let Some(JitMap::Scalar { val_shape_id, entries, .. }) = ctx.maps.get(idx) else {
                unreachable!()
            };
            let demote = if *val_shape_id != u32::MAX && Arc::strong_count(entries) > 1 {
                *val_shape_id
            } else {
                u32::MAX
            };
            let hit = entries.get(&key_id).copied();
            if let Some(pair) = new_cache_entry {
                ctx.string_key_cache[c_idx] = Some(pair);
                ctx.string_key_cache_dirty = true;
            }
            match hit {
                Some(v) => {
                    if demote != u32::MAX {
                        super::demote_shared_child_caps(ctx, demote, &[v]);
                    }
                    ctx.wide_tmp[0] = v;
                    1
                }
                None => {
                    ctx.wide_tmp[0] = 0;
                    0
                }
            }
        }
        Some(JitMap::ScalarPersistent { .. }) => {
            let key_id = match lookup_existing_text_key_id(ctx, text_handle) {
                None => return 0,
                Some(None) => {
                    ctx.wide_tmp[0] = 0;
                    return 0;
                }
                Some(Some(id_u64)) => id_u64,
            };
            let Some(JitMap::ScalarPersistent { entries, .. }) = ctx.maps.get(idx) else {
                unreachable!()
            };
            match entries.get(&key_id) {
                Some(&v) => {
                    ctx.wide_tmp[0] = v;
                    1
                }
                None => {
                    ctx.wide_tmp[0] = 0;
                    0
                }
            }
        }
        _ => {
            ctx.fault = FAULT_INVALID_VALUE;
            0
        }
    }
}

pub(super) extern "C" fn jit_map_get_text_tmp(ctx: *mut JitContext, handle: u64, text_handle: u64) -> u8 {
    let ctx = unsafe { &mut *ctx };
    let idx = handle as usize;
    if !ensure_native_map(ctx, idx) {
        return 0;
    }
    match ctx.maps.get(idx) {
        Some(JitMap::Multi { key_slots: 1, .. }) => {
            let key_id = match lookup_existing_text_key_id(ctx, text_handle) {
                None | Some(None) => return 0,
                Some(Some(id_u64)) => id_u64,
            };
            let Some(JitMap::Multi { val_shape_id, entries, .. }) = ctx.maps.get(idx) else {
                unreachable!()
            };
            let demote = if *val_shape_id != u32::MAX && Arc::strong_count(entries) > 1 {
                *val_shape_id
            } else {
                u32::MAX
            };
            let key_slot = [key_id];
            match entries.get(&key_slot[..]) {
                Some(v) => {
                    let vlen = v.len();
                    ctx.vec_tmp[..vlen].copy_from_slice(v);
                    if demote != u32::MAX {
                        super::demote_shared_child_caps_vec_tmp(ctx, demote, 0..vlen);
                    }
                    1
                }
                None => 0,
            }
        }
        _ => {
            ctx.fault = FAULT_INVALID_VALUE;
            0
        }
    }
}

#[inline(always)]
fn with_ephemeral_concat_str<R>(
    ctx: &mut JitContext<'_>,
    left_handle: u64,
    right_handle: u64,
    f: impl FnOnce(&mut JitContext<'_>, &str) -> R,
) -> Option<R> {
    if left_handle == ctx.text_fast_handle || right_handle == ctx.text_fast_handle {
        ctx.sync_text_fast();
    }
    let (total_len, stack_opt, heap_opt) = {
        let left_s = super::text::resolve_str(ctx, left_handle)?;
        let right_s = super::text::resolve_str(ctx, right_handle)?;
        let total = left_s.len().checked_add(right_s.len())?;
        let avail = ctx.max_memory_bytes.saturating_sub(ctx.heap_bytes);
        if total > avail {
            ctx.fault = FAULT_MEMORY;
            return None;
        }
        if total <= 256 {
            let mut buf = [0u8; 256];
            buf[..left_s.len()].copy_from_slice(left_s.as_bytes());
            buf[left_s.len()..total].copy_from_slice(right_s.as_bytes());
            (total, Some(buf), None)
        } else {
            let mut s = String::with_capacity(total);
            s.push_str(left_s);
            s.push_str(right_s);
            (total, None, Some(s))
        }
    };
    ctx.peak_heap_bytes = ctx.peak_heap_bytes.max(ctx.heap_bytes.saturating_add(total_len));
    if let Some(ref buf) = stack_opt {
        let key_str = unsafe { std::str::from_utf8_unchecked(&buf[..total_len]) };
        Some(f(ctx, key_str))
    } else {
        let s = heap_opt.unwrap();
        Some(f(ctx, s.as_str()))
    }
}

pub(super) extern "C" fn jit_map_get_concat_text1(
    ctx: *mut JitContext,
    handle: u64,
    left_handle: u64,
    right_handle: u64,
) -> u8 {
    let ctx = unsafe { &mut *ctx };
    // Fast path for two immutable compile-time string constants hitting string_key_cache.
    let both_const = (left_handle & right_handle & CONST_TEXT_TAG) != 0;
    let pair_token = if both_const {
        let l_idx = left_handle & !CONST_TEXT_TAG;
        let r_idx = right_handle & !CONST_TEXT_TAG;
        if l_idx <= 0x3FFF_FFFF && r_idx <= 0x3FFF_FFFF {
            Some((1u64 << 62) | (l_idx << 30) | r_idx)
        } else {
            None
        }
    } else {
        None
    };
    if let Some(tok) = pair_token {
        let c_idx = (tok as usize ^ ((tok >> 30) as usize)) % KEY_CACHE_SIZE;
        if let Some((_, key_id)) = ctx.string_key_cache[c_idx].filter(|&(src, _)| src == tok) {
            let idx = handle as usize;
            if let Some(hdr) = ctx.map_scalar_headers.get(idx) {
                if !hdr.ptr.is_null() && hdr.len <= 8 {
                    let slice = unsafe { std::slice::from_raw_parts(hdr.ptr as *const [u64; 2], hdr.len as usize) };
                    for &[k, v] in slice {
                        if k == key_id {
                            ctx.wide_tmp[0] = v;
                            return 1;
                        }
                    }
                    ctx.wide_tmp[0] = 0;
                    return 0;
                }
            }
            match ctx.maps.get(idx) {
                Some(JitMap::Scalar { entries, .. }) => {
                    return match entries.get(&key_id) {
                        Some(&v) => { ctx.wide_tmp[0] = v; 1 }
                        None => { ctx.wide_tmp[0] = 0; 0 }
                    };
                }
                Some(JitMap::ScalarPersistent { entries, .. }) => {
                    return match entries.get(&key_id) {
                        Some(&v) => { ctx.wide_tmp[0] = v; 1 }
                        None => { ctx.wide_tmp[0] = 0; 0 }
                    };
                }
                _ => {}
            }
        }
    }
    if !ensure_native_map(ctx, handle as usize) {
        return 0;
    }
    let Some(res) = with_ephemeral_concat_str(ctx, left_handle, right_handle, |ctx, key_str| {
        let idx = handle as usize;
        match ctx.maps.get(idx) {
            Some(JitMap::Scalar { .. }) => {
                let Some(key_id) = lookup_existing_str_key_id(ctx, key_str) else {
                    ctx.wide_tmp[0] = 0;
                    return 0;
                };
                if let Some(tok) = pair_token {
                    let c_idx = (tok as usize ^ ((tok >> 30) as usize)) % KEY_CACHE_SIZE;
                    ctx.string_key_cache[c_idx] = Some((tok, key_id));
                    ctx.string_key_cache_dirty = true;
                }
                if let Some(hdr) = ctx.map_scalar_headers.get(idx) {
                    if !hdr.ptr.is_null() && hdr.len <= 8 {
                        let slice = unsafe { std::slice::from_raw_parts(hdr.ptr as *const [u64; 2], hdr.len as usize) };
                        for &[k, v] in slice {
                            if k == key_id {
                                ctx.wide_tmp[0] = v;
                                return 1;
                            }
                        }
                        ctx.wide_tmp[0] = 0;
                        return 0;
                    }
                }
                let Some(JitMap::Scalar { entries, .. }) = ctx.maps.get(idx) else {
                    unreachable!()
                };
                match entries.get(&key_id) {
                    Some(&v) => { ctx.wide_tmp[0] = v; 1 }
                    None => { ctx.wide_tmp[0] = 0; 0 }
                }
            }
            Some(JitMap::ScalarPersistent { .. }) => {
                let Some(key_id) = lookup_existing_str_key_id(ctx, key_str) else {
                    ctx.wide_tmp[0] = 0;
                    return 0;
                };
                if let Some(tok) = pair_token {
                    let c_idx = (tok as usize ^ ((tok >> 30) as usize)) % KEY_CACHE_SIZE;
                    ctx.string_key_cache[c_idx] = Some((tok, key_id));
                    ctx.string_key_cache_dirty = true;
                }
                let Some(JitMap::ScalarPersistent { entries, .. }) = ctx.maps.get(idx) else {
                    unreachable!()
                };
                match entries.get(&key_id) {
                    Some(&v) => { ctx.wide_tmp[0] = v; 1 }
                    None => { ctx.wide_tmp[0] = 0; 0 }
                }
            }
            _ => {
                ctx.fault = FAULT_INVALID_VALUE;
                0
            }
        }
    }) else {
        if ctx.fault == 0 {
            ctx.fault = FAULT_INVALID_VALUE;
        }
        return 0;
    };
    res
}

pub(super) extern "C" fn jit_map_get_concat_text_tmp(
    ctx: *mut JitContext,
    handle: u64,
    left_handle: u64,
    right_handle: u64,
) -> u8 {
    let ctx = unsafe { &mut *ctx };
    if !ensure_native_map(ctx, handle as usize) {
        return 0;
    }
    let Some(res) = with_ephemeral_concat_str(ctx, left_handle, right_handle, |ctx, key_str| {
        match ctx.maps.get(handle as usize) {
            Some(JitMap::Multi { key_slots: 1, .. }) => {
                let Some(key_id) = lookup_existing_str_key_id(ctx, key_str) else {
                    return 0;
                };
                let Some(JitMap::Multi { val_shape_id, entries, .. }) = ctx.maps.get(handle as usize) else {
                    unreachable!()
                };
                let demote = if *val_shape_id != u32::MAX && Arc::strong_count(entries) > 1 {
                    *val_shape_id
                } else {
                    u32::MAX
                };
                let key_slot = [key_id];
                match entries.get(&key_slot[..]) {
                    Some(v) => {
                        let vlen = v.len();
                        ctx.vec_tmp[..vlen].copy_from_slice(v);
                        if demote != u32::MAX {
                            super::demote_shared_child_caps_vec_tmp(ctx, demote, 0..vlen);
                        }
                        1
                    }
                    None => 0,
                }
            }
            _ => {
                ctx.fault = FAULT_INVALID_VALUE;
                0
            }
        }
    }) else {
        if ctx.fault == 0 {
            ctx.fault = FAULT_INVALID_VALUE;
        }
        return 0;
    };
    res
}

pub(super) extern "C" fn jit_map_remove1(
    ctx: *mut JitContext,
    handle: u64,
    key: u64,
    moved: u8,
) -> u64 {
    let ctx = unsafe { &mut *ctx };
    let idx = handle as usize;
    if let Some(JitMap::ScalarPersistent { max_len, entries }) = ctx.maps.get(idx) {
        let max_len = *max_len;
        if !entries.index.contains_key(&key) {
            ctx.wide_tmp[0] = 0;
            ctx.wide_tmp[1] = 0;
            if moved != 0 {
                return idx as u64;
            }
            let cloned = JitMap::ScalarPersistent { max_len, entries: Arc::clone(entries) };
            if let Some(hdr) = ctx.map_scalar_headers.get_mut(idx) {
                hdr.writable_cap = 0;
            }
            return ctx.push_map(cloned);
        }
        let outer_unique = moved != 0 && Arc::strong_count(entries) == 1;
        if !outer_unique && ctx.max_memory_bytes != usize::MAX {
            let bytes = size_of::<PersistentScalarTable>()
                .saturating_add(entries.index_clone_bytes())
                .saturating_add(entries.entries.path_copy_bytes());
            if !check_mem(ctx, bytes) {
                return 0;
            }
        }
        let (removed, compact_work, target_idx) = if outer_unique {
            let JitMap::ScalarPersistent { entries, .. } = &mut ctx.maps[idx] else { ctx.fault = FAULT_INVALID_VALUE; return 0; };
            let Some(pst) = Arc::get_mut(entries) else { ctx.fault = FAULT_INVALID_VALUE; return 0; };
            let (removed, compact_work) = match pst.remove(&key) {
                Some((v, work)) => (Some(v), work),
                None => (None, 0),
            };
            ctx.sync_map_header(idx);
            (removed, compact_work, idx)
        } else {
            let JitMap::ScalarPersistent { entries, .. } = &ctx.maps[idx] else { ctx.fault = FAULT_INVALID_VALUE; return 0; };
            let mut new_pst = (**entries).clone();
            let (removed, compact_work) = match new_pst.remove(&key) {
                Some((v, work)) => (Some(v), work),
                None => (None, 0),
            };
            let new_arc = Arc::new(new_pst);
            let target_idx = if moved != 0 {
                let JitMap::ScalarPersistent { entries, .. } = &mut ctx.maps[idx] else { ctx.fault = FAULT_INVALID_VALUE; return 0; };
                *entries = new_arc;
                ctx.sync_map_header(idx);
                idx
            } else {
                ctx.push_map(JitMap::ScalarPersistent { max_len, entries: new_arc }) as usize
            };
            (removed, compact_work, target_idx)
        };
        if compact_work > 0 {
            ctx.slice_fuel = ctx.slice_fuel.saturating_sub(compact_work as i64);
            if ctx.slice_fuel < 0 && super::jit_safepoint(ctx) != 0 {
                return 0;
            }
        }
        match removed {
            Some(v) => {
                ctx.wide_tmp[0] = 1;
                ctx.wide_tmp[1] = v;
            }
            None => {
                ctx.wide_tmp[0] = 0;
                ctx.wide_tmp[1] = 0;
            }
        }
        return target_idx as u64;
    }
    let Some(target_idx) = ensure_writable(ctx, idx, moved) else { return 0; };
    let (removed, compact_work) = match &mut ctx.maps[target_idx] {
        JitMap::Scalar { entries, .. } => {
            let Some(st) = Arc::get_mut(entries) else { ctx.fault = FAULT_INVALID_VALUE; return 0; };
            match st.remove(&key) {
                Some((v, work)) => (Some(v), work),
                None => (None, 0),
            }
        }
        JitMap::ScalarPersistent { entries, .. } => {
            let Some(st) = Arc::get_mut(entries) else { ctx.fault = FAULT_INVALID_VALUE; return 0; };
            match st.remove(&key) {
                Some((v, work)) => (Some(v), work),
                None => (None, 0),
            }
        }
        JitMap::Multi { .. } | JitMap::Host { .. } => {
            ctx.fault = FAULT_INVALID_VALUE;
            return 0;
        }
    };
    ctx.sync_map_header(target_idx);
    if compact_work > 0 {
        ctx.slice_fuel = ctx.slice_fuel.saturating_sub(compact_work as i64);
        if ctx.slice_fuel < 0 && super::jit_safepoint(ctx) != 0 {
            return 0;
        }
    }
    match removed {
        Some(v) => {
            ctx.wide_tmp[0] = 1;
            ctx.wide_tmp[1] = v;
        }
        None => {
            ctx.wide_tmp[0] = 0;
            ctx.wide_tmp[1] = 0;
        }
    }
    target_idx as u64
}

fn resolve_text_remove_target(
    ctx: &mut JitContext,
    idx: usize,
    text_handle: u64,
    moved: u8,
) -> Option<Result<(usize, u64, u8), u64>> {
    match ctx.maps.get(idx) {
        Some(JitMap::Host { entries, .. }) => {
            let Some(key_str) = super::text::resolve_str(ctx, text_handle) else {
                ctx.fault = FAULT_INVALID_VALUE;
                return None;
            };
            if entries.get_text(key_str).is_none() {
                if moved != 0 {
                    return Some(Err(idx as u64));
                }
                let cloned = budgeted_clone(ctx, idx)?;
                return Some(Err(ctx.push_map(cloned)));
            }
            let target_idx = ensure_writable(ctx, idx, moved)?;
            let Some(key_id) = lookup_existing_text_key_id(ctx, text_handle)? else {
                ctx.fault = FAULT_INVALID_VALUE;
                return None;
            };
            Some(Ok((target_idx, key_id, 1)))
        }
        Some(_) => {
            let key_id = lookup_existing_text_key_id(ctx, text_handle)?.unwrap_or(u64::MAX);
            Some(Ok((idx, key_id, moved)))
        }
        None => {
            ctx.fault = FAULT_INVALID_VALUE;
            None
        }
    }
}

pub(super) extern "C" fn jit_map_remove_text1(
    ctx: *mut JitContext,
    handle: u64,
    text_handle: u64,
    moved: u8,
) -> u64 {
    let ctx_ref = unsafe { &mut *ctx };
    match resolve_text_remove_target(ctx_ref, handle as usize, text_handle, moved) {
        Some(Ok((target_idx, key_id, target_moved))) => {
            jit_map_remove1(ctx, target_idx as u64, key_id, target_moved)
        }
        Some(Err(ret_handle)) => {
            ctx_ref.wide_tmp[0] = 0;
            ctx_ref.wide_tmp[1] = 0;
            ret_handle
        }
        None => 0,
    }
}

pub(super) extern "C" fn jit_map_remove_text_tmp(
    ctx: *mut JitContext,
    handle: u64,
    text_handle: u64,
    moved: u8,
) -> u64 {
    let ctx_ref = unsafe { &mut *ctx };
    match resolve_text_remove_target(ctx_ref, handle as usize, text_handle, moved) {
        Some(Ok((target_idx, key_id, target_moved))) => {
            ctx_ref.map_key_tmp[0] = key_id;
            jit_map_remove_tmp(ctx, target_idx as u64, target_moved)
        }
        Some(Err(ret_handle)) => {
            ctx_ref.wide_tmp[0] = 0;
            ret_handle
        }
        None => 0,
    }
}

/// Fast register-argument put for 1-slot key, 2-slot value maps (e.g. `Map<atom, Term>`).
pub(super) extern "C" fn jit_map_put_1x2(
    ctx: *mut JitContext,
    handle: u64,
    moved: u8,
    k: u64,
    v0: u64,
    v1: u64,
) -> u64 {
    let ctx = unsafe { &mut *ctx };
    if moved != 0 {
        let idx = handle as usize;
        if let Some(JitMap::Multi { max_len, entries, .. }) = ctx.maps.get_mut(idx) {
            if let Some(mt) = Arc::get_mut(entries) {
                if mt.is_flat1x2() {
                    let n = mt.flat1x2_len as usize;
                    for e in &mut mt.flat1x2[..n] {
                        if e[0] == k {
                            e[1] = v0;
                            e[2] = v1;
                            return handle;
                        }
                    }
                    if n >= *max_len {
                        ctx.fault = FAULT_INVALID_VALUE;
                        return 0;
                    }
                    if n < 8 {
                        if 24 > ctx.max_memory_bytes.saturating_sub(ctx.heap_bytes) {
                            ctx.fault = FAULT_MEMORY;
                            return 0;
                        }
                        ctx.heap_bytes += 24;
                        mt.flat1x2[n] = [k, v0, v1];
                        mt.flat1x2_len = (n + 1) as u8;
                        ctx.map_scalar_headers[idx].len = (n + 1) as u32;
                        return handle;
                    }
                }
            }
        }
    }
    ctx.map_key_tmp[0] = k;
    ctx.vec_tmp[0] = v0;
    ctx.vec_tmp[1] = v1;
    jit_map_put_tmp(ctx, handle, moved)
}

/// Multi-slot put: key in `ctx.map_key_tmp[..key_slots]`, value in `ctx.vec_tmp[..val_slots]`.
pub(super) extern "C" fn jit_map_put_tmp(ctx: *mut JitContext, handle: u64, moved: u8) -> u64 {
    let ctx = unsafe { &mut *ctx };
    let idx = handle as usize;
    let saved = match ctx.maps.get(idx) {
        Some(m) if moved != 0 && m.is_unique() => None,
        Some(JitMap::Multi { key_slots, val_slots, .. })
        | Some(JitMap::Host { key_slots, val_slots, .. }) => Some((
            ctx.map_key_tmp[..*key_slots].to_vec(),
            ctx.vec_tmp[..*val_slots].to_vec(),
        )),
        Some(JitMap::Scalar { .. }) | Some(JitMap::ScalarPersistent { .. }) | None => {
            ctx.fault = FAULT_INVALID_VALUE;
            return 0;
        }
    };
    let Some(target_idx) = ensure_writable(ctx, idx, moved) else { return 0; };
    match &mut ctx.maps[target_idx] {
        JitMap::Multi { key_slots, val_slots, max_len, entries, .. } => {
            let Some(mt) = Arc::get_mut(entries) else { ctx.fault = FAULT_INVALID_VALUE; return 0; };
            let (key, value): (&[u64], &[u64]) = match &saved {
                Some((k, v)) => (k.as_slice(), v.as_slice()),
                None => (&ctx.map_key_tmp[..*key_slots], &ctx.vec_tmp[..*val_slots]),
            };
            if mt.is_flat1x2() {
                let k = key[0];
                let v0 = value[0];
                let v1 = value[1];
                let n = mt.flat1x2_len as usize;
                for e in &mut mt.flat1x2[..n] {
                    if e[0] == k {
                        e[1] = v0;
                        e[2] = v1;
                        return target_idx as u64;
                    }
                }
                if n >= *max_len {
                    ctx.fault = FAULT_INVALID_VALUE;
                    return 0;
                }
                if n < 8 {
                    if 24 > ctx.max_memory_bytes.saturating_sub(ctx.heap_bytes) {
                        ctx.fault = FAULT_MEMORY;
                        return 0;
                    }
                    ctx.heap_bytes += 24;
                    mt.flat1x2[n] = [k, v0, v1];
                    mt.flat1x2_len = (n + 1) as u8;
                    ctx.map_scalar_headers[target_idx].len = (n + 1) as u32;
                    return target_idx as u64;
                }
                if !mt.spill_to_table(&mut ctx.heap_bytes, ctx.max_memory_bytes) {
                    ctx.fault = FAULT_MEMORY;
                    return 0;
                }
                mt.table.push_new_unchecked(SmallSlots::from_slice(key), SmallSlots::from_slice(value));
                ctx.map_scalar_headers[target_idx] = ScalarMapHeader {
                    ptr: std::ptr::null(),
                    len: u32::MAX,
                    writable_cap: 0,
                };
                return target_idx as u64;
            }
            if *val_slots > 4 {
                mt.pooled_val_slots = (*val_slots).min(u16::MAX as usize) as u16;
            }
            let table = &mut mt.table;
            let val_pool = &mut mt.val_pool;
            if let Some(existing) = table.get_mut(key) {
                existing.copy_overwrite(value, val_pool);
                return target_idx as u64;
            }
            if table.len() >= *max_len {
                ctx.fault = FAULT_INVALID_VALUE;
                return 0;
            }
            let words = key_slots.saturating_mul(2).saturating_add(*val_slots);
            if !table.reserve_slots(table.entries.len() + 1, words, &mut ctx.heap_bytes, ctx.max_memory_bytes) {
                ctx.fault = FAULT_MEMORY;
                return 0;
            }
            if *val_slots > 4 && val_pool.try_reserve(*val_slots).is_err() {
                ctx.fault = FAULT_MEMORY;
                return 0;
            }
            let v_slot = SmallSlots::from_slice_in_pool(value, val_pool);
            table.push_new_unchecked(SmallSlots::from_slice(key), v_slot);
        }
        JitMap::Scalar { .. } | JitMap::ScalarPersistent { .. } | JitMap::Host { .. } => {
            ctx.fault = FAULT_INVALID_VALUE;
            return 0;
        }
    }
    target_idx as u64
}

/// Multi-slot get: key in `ctx.map_key_tmp[..key_slots]`; value written to `ctx.vec_tmp[..val_slots]`.
pub(super) extern "C" fn jit_map_get_tmp(ctx: *mut JitContext, handle: u64) -> u8 {
    let ctx = unsafe { &mut *ctx };
    let idx = handle as usize;
    if !ensure_native_map(ctx, idx) {
        return 0;
    }
    match ctx.maps.get(idx) {
        Some(JitMap::Multi { key_slots, val_shape_id, entries, .. }) => {
            let demote = if *val_shape_id != u32::MAX && Arc::strong_count(entries) > 1 {
                *val_shape_id
            } else {
                u32::MAX
            };
            if entries.is_flat1x2() {
                return match entries.get_1x2(ctx.map_key_tmp[0]) {
                    Some([v0, v1]) => {
                        ctx.vec_tmp[0] = v0;
                        ctx.vec_tmp[1] = v1;
                        if demote != u32::MAX {
                            super::demote_shared_child_caps(ctx, demote, &[v0, v1]);
                        }
                        1
                    }
                    None => 0,
                };
            }
            match entries.get(&ctx.map_key_tmp[..*key_slots]) {
                Some(v) => {
                    let vlen = v.len();
                    ctx.vec_tmp[..vlen].copy_from_slice(v);
                    if demote != u32::MAX {
                        super::demote_shared_child_caps_vec_tmp(ctx, demote, 0..vlen);
                    }
                    1
                }
                None => 0,
            }
        }
        _ => {
            ctx.fault = FAULT_INVALID_VALUE;
            0
        }
    }
}

/// Multi-slot remove: key in `ctx.map_key_tmp[..key_slots]`; tag in `ctx.wide_tmp[0]`, value in `ctx.vec_tmp`.
pub(super) extern "C" fn jit_map_remove_tmp(ctx: *mut JitContext, handle: u64, moved: u8) -> u64 {
    let ctx = unsafe { &mut *ctx };
    let idx = handle as usize;
    let saved_key = match ctx.maps.get(idx) {
        Some(m) if moved != 0 && m.is_unique() => None,
        Some(JitMap::Multi { key_slots, .. }) | Some(JitMap::Host { key_slots, .. }) => {
            Some(ctx.map_key_tmp[..*key_slots].to_vec())
        }
        Some(JitMap::Scalar { .. }) | Some(JitMap::ScalarPersistent { .. }) | None => {
            ctx.fault = FAULT_INVALID_VALUE;
            return 0;
        }
    };
    let Some(target_idx) = ensure_writable(ctx, idx, moved) else { return 0; };
    let key_tmp = &ctx.map_key_tmp;
    let (removed, compact_work) = match &mut ctx.maps[target_idx] {
        JitMap::Multi { key_slots, entries, .. } => {
            let key: &[u64] = match &saved_key {
                Some(k) => k.as_slice(),
                None => &key_tmp[..*key_slots],
            };
            let Some(st) = Arc::get_mut(entries) else { ctx.fault = FAULT_INVALID_VALUE; return 0; };
            match st.remove(key) {
                Some((v, work)) => (Some(v), work),
                None => (None, 0),
            }
        }
        JitMap::Scalar { .. } | JitMap::ScalarPersistent { .. } | JitMap::Host { .. } => {
            ctx.fault = FAULT_INVALID_VALUE;
            return 0;
        }
    };
    if compact_work > 0 {
        ctx.slice_fuel = ctx.slice_fuel.saturating_sub(compact_work as i64);
        if ctx.slice_fuel < 0 && super::jit_safepoint(ctx) != 0 {
            return 0;
        }
    }
    match removed {
        Some(v) => {
            ctx.sync_map_header(target_idx);
            ctx.wide_tmp[0] = 1;
            ctx.vec_tmp[..v.len()].copy_from_slice(&v);
        }
        None => {
            ctx.wide_tmp[0] = 0;
        }
    }
    target_idx as u64
}

pub(super) fn map_eq_with_action(
    ctx: &mut JitContext,
    left: u64,
    right: u64,
    sub: &super::EqAction,
) -> bool {
    let (li, ri) = (left as usize, right as usize);
    if matches!(ctx.maps.get(li), Some(JitMap::Host { .. })) {
        let Some(m) = materialize_host(ctx, li) else { return false; };
        ctx.maps[li] = m;
        ctx.sync_map_header(li);
    }
    if matches!(ctx.maps.get(ri), Some(JitMap::Host { .. })) {
        let Some(m) = materialize_host(ctx, ri) else { return false; };
        ctx.maps[ri] = m;
        ctx.sync_map_header(ri);
    }
    enum Snap {
        Scalar(Vec<(u64, u64)>),
        Multi(usize, usize, Arc<MultiTable>),
    }
    let ls = match ctx.maps.get(li) {
        Some(JitMap::Scalar { entries, .. }) => Snap::Scalar(entries.iter().map(|(&k, &v)| (k, v)).collect()),
        Some(JitMap::ScalarPersistent { entries, .. }) => Snap::Scalar(entries.iter().copied().collect()),
        Some(JitMap::Multi { key_slots, val_slots, entries, .. }) => Snap::Multi(*key_slots, *val_slots, Arc::clone(entries)),
        _ => return false,
    };
    let rs = match ctx.maps.get(ri) {
        Some(JitMap::Scalar { entries, .. }) => Snap::Scalar(entries.iter().map(|(&k, &v)| (k, v)).collect()),
        Some(JitMap::ScalarPersistent { entries, .. }) => Snap::Scalar(entries.iter().copied().collect()),
        Some(JitMap::Multi { key_slots, val_slots, entries, .. }) => Snap::Multi(*key_slots, *val_slots, Arc::clone(entries)),
        _ => return false,
    };
    match (ls, rs) {
        (Snap::Scalar(pa), Snap::Scalar(pb)) => {
            pa.len() == pb.len()
                && pa.iter().zip(pb.iter()).all(|((ka, va), (kb, vb))| {
                    ka == kb && super::eval_eq_action(ctx, sub, &[*va], &[*vb])
                })
        }
        (Snap::Multi(ak, av, ea), Snap::Multi(bk, bv, eb)) => {
            ak == bk
                && av == bv
                && ea.len() == eb.len()
                && ea.iter().zip(eb.iter()).all(|((ka, va), (kb, vb))| {
                    ka == kb && super::eval_eq_action(ctx, sub, va, vb)
                })
        }
        _ => false,
    }
}

pub(super) extern "C" fn jit_map_eq(ctx: *mut JitContext, left: u64, right: u64, val_plan_id: u32) -> u8 {
    let ctx = unsafe { &mut *ctx };
    let (li, ri) = (left as usize, right as usize);
    if matches!(ctx.maps.get(li), Some(JitMap::Host { .. }))
        && matches!(ctx.maps.get(ri), Some(JitMap::Host { .. }))
    {
        let (eq, work) = match (ctx.maps.get(li), ctx.maps.get(ri)) {
            (Some(JitMap::Host { entries: a, .. }), Some(JitMap::Host { entries: b, .. })) => {
                (u8::from(a == b), a.len().max(b.len()))
            }
            _ => (0, 0),
        };
        if work > 0 {
            ctx.slice_fuel = ctx.slice_fuel.saturating_sub(work as i64);
            if ctx.slice_fuel < 0 && super::jit_safepoint(ctx) != 0 {
                return 0;
            }
        }
        return eq;
    }
    if let (Some(a), Some(b)) = (ctx.maps.get(li), ctx.maps.get(ri)) {
        if a.len() != b.len() { return 0; }
    }
    if matches!(ctx.maps.get(li), Some(JitMap::Host { .. })) {
        let Some(m) = materialize_host(ctx, li) else { return 0; };
        ctx.maps[li] = m;
        ctx.sync_map_header(li);
    }
    if matches!(ctx.maps.get(ri), Some(JitMap::Host { .. })) {
        let Some(m) = materialize_host(ctx, ri) else { return 0; };
        ctx.maps[ri] = m;
        ctx.sync_map_header(ri);
    }
    if val_plan_id != u32::MAX {
        enum MapPairs {
            Scalar(Vec<(u64, u64)>),
            Multi(usize, usize, Arc<MultiTable>),
        }
        let left_snap = match ctx.maps.get(li) {
            Some(JitMap::Scalar { entries, .. }) => MapPairs::Scalar(entries.iter().map(|(&k, &v)| (k, v)).collect()),
            Some(JitMap::ScalarPersistent { entries, .. }) => MapPairs::Scalar(entries.iter().copied().collect()),
            Some(JitMap::Multi { key_slots, val_slots, entries, .. }) => MapPairs::Multi(*key_slots, *val_slots, Arc::clone(entries)),
            _ => return 0,
        };
        let right_snap = match ctx.maps.get(ri) {
            Some(JitMap::Scalar { entries, .. }) => MapPairs::Scalar(entries.iter().map(|(&k, &v)| (k, v)).collect()),
            Some(JitMap::ScalarPersistent { entries, .. }) => MapPairs::Scalar(entries.iter().copied().collect()),
            Some(JitMap::Multi { key_slots, val_slots, entries, .. }) => MapPairs::Multi(*key_slots, *val_slots, Arc::clone(entries)),
            _ => return 0,
        };
        let (eq, work) = match (left_snap, right_snap) {
            (MapPairs::Scalar(pa), MapPairs::Scalar(pb)) => {
                if pa.len() != pb.len() {
                    return 0;
                }
                let mut ok = true;
                for ((ka, va), (kb, vb)) in pa.iter().zip(pb.iter()) {
                    if ka != kb || (va != vb && !super::slots_equal_by_id(ctx, val_plan_id, &[*va], &[*vb])) {
                        ok = false;
                        break;
                    }
                }
                (u8::from(ok), pa.len())
            }
            (MapPairs::Multi(ak, av, ea), MapPairs::Multi(bk, bv, eb)) => {
                if ak != bk || av != bv || ea.len() != eb.len() {
                    return 0;
                }
                let mut ok = true;
                for ((ka, va), (kb, vb)) in ea.iter().zip(eb.iter()) {
                    if ka != kb || (va != vb && !super::slots_equal_by_id(ctx, val_plan_id, va, vb)) {
                        ok = false;
                        break;
                    }
                }
                (u8::from(ok), ea.raw_entries_len().max(eb.raw_entries_len()))
            }
            _ => (0, 0),
        };
        if work > 0 {
            ctx.slice_fuel = ctx.slice_fuel.saturating_sub(work as i64);
            if ctx.slice_fuel < 0 && super::jit_safepoint(ctx) != 0 {
                return 0;
            }
        }
        return eq;
    }
    let (eq, work) = match (ctx.maps.get(li), ctx.maps.get(ri)) {
        (Some(JitMap::Scalar { entries: a, .. }), Some(JitMap::Scalar { entries: b, .. })) => {
            (u8::from(a == b), a.raw_entries_len().max(b.raw_entries_len()))
        }
        (Some(JitMap::ScalarPersistent { entries: a, .. }), Some(JitMap::ScalarPersistent { entries: b, .. })) => {
            (u8::from(a == b), a.entries.len().max(b.entries.len()))
        }
        (Some(JitMap::Scalar { entries: a, .. }), Some(JitMap::ScalarPersistent { entries: b, .. })) => {
            (u8::from(a.len() == b.len() && a.iter().map(|(&k, &v)| (k, v)).eq(b.iter().copied())), a.raw_entries_len().max(b.entries.len()))
        }
        (Some(JitMap::ScalarPersistent { entries: a, .. }), Some(JitMap::Scalar { entries: b, .. })) => {
            (u8::from(a.len() == b.len() && a.iter().copied().eq(b.iter().map(|(&k, &v)| (k, v)))), a.entries.len().max(b.raw_entries_len()))
        }
        (
            Some(JitMap::Multi { key_slots: ak, val_slots: av, entries: a, .. }),
            Some(JitMap::Multi { key_slots: bk, val_slots: bv, entries: b, .. }),
        ) => (u8::from(ak == bk && av == bv && a == b), a.raw_entries_len().max(b.raw_entries_len())),
        _ => (0, 0),
    };
    if work > 0 {
        ctx.slice_fuel = ctx.slice_fuel.saturating_sub(work as i64);
        if ctx.slice_fuel < 0 && super::jit_safepoint(ctx) != 0 {
            return 0;
        }
    }
    eq
}

const _: fn() = || { fn assert_send_sync<T: Send + Sync>() {} assert_send_sync::<JitMap>(); };

#[cfg(test)]
mod table_tests {
    use super::OrderedTable;

    #[test]
    fn tight_reservations_and_compaction_keep_storage_and_order() {
        let mut table = OrderedTable::<u64, u64>::new();
        let stride = OrderedTable::<u64, u64>::slot_bytes(0).unwrap();
        let limit = 70 * stride;
        let mut used = 0;
        assert!(!table.reserve_slots(70, 0, &mut used, limit - 1));
        assert_eq!((used, table.entries.capacity(), table.index.capacity()), (0, 0, 0));
        assert!(table.reserve_slots(70, 0, &mut used, limit));
        for key in 0..70 { table.insert(key, key); }
        let capacity = table.entries.capacity();
        for key in 0..36 { assert_eq!(table.remove(&key).map(|(v, _)| v), Some(key)); }
        assert_eq!(table.entries.capacity(), capacity);
        for i in 0..34 { assert_eq!(table.at(i).unwrap().0.0, i as u64 + 36); }
        assert!(table.reserve_slots(70, 0, &mut used, limit));
        assert!(!table.reserve_slots(71, 0, &mut used, limit));
        assert_eq!(used, limit);
    }

    #[test]
    fn persistent_scalar_table_shares_index_and_preserves_snapshots_and_order() {
        use super::{PersistentScalarTable, ScalarTable};
        use std::sync::Arc;

        let mut st = ScalarTable::new();
        for k in 0u64..1024 {
            st.insert(k, k * 10);
        }
        let p0 = PersistentScalarTable::from_scalar_table(st);
        let mut p1 = p0.clone();
        // Existing-key update path-copies only EntryTree and shares `index` untouched!
        let pos = p1.index.get(&500).unwrap();
        assert!(p1.entries.set_value(pos, 999_999));
        assert!(Arc::ptr_eq(&p0.index.root, &p1.index.root), "existing-key update must share index untouched");
        assert_eq!(p0.get(&500), Some(&5000));
        assert_eq!(p1.get(&500), Some(&999_999));
        assert_eq!(p1.get(&0), Some(&0));
        assert_eq!(p1.get(&1023), Some(&10230));
        assert!(p0 != p1);
        assert!(p0 == p0.clone());

        // New-key insert detaches index without mutating p0
        p1.insert_new(2000, 42);
        assert!(!Arc::ptr_eq(&p0.index.root, &p1.index.root));
        assert_eq!(p0.len(), 1024);
        assert_eq!(p0.get(&2000), None);
        assert_eq!(p1.len(), 1025);
        assert_eq!(p1.get(&2000), Some(&42));

        // Remove > 50% triggers compaction while preserving insertion order and p0 untouched
        for k in 0u64..600 {
            assert!(p1.remove(&k).is_some());
        }
        assert_eq!(p0.len(), 1024);
        assert_eq!(p0.get(&10), Some(&100));
        assert_eq!(p1.len(), 425);
        assert_eq!(p1.at(0).unwrap().0, &(600, 6000));
        assert_eq!(p1.at(424).unwrap().0, &(2000, 42));
    }

    #[test]
    fn multi_table_flat1x2_insert_remove_and_spill_parity() {
        use super::{MultiTable, SmallSlots};

        let mut mt = MultiTable::new_flat1x2();
        assert!(mt.is_flat1x2());
        for i in 0u64..8 {
            mt.flat1x2[i as usize] = [100 + i, i * 10, i * 100];
            mt.flat1x2_len = (i + 1) as u8;
        }
        assert_eq!(mt.len(), 8);
        assert_eq!(mt.get_1x2(103), Some([30, 300]));
        assert_eq!(mt.get(&[107]), Some(&[70u64, 700u64][..]));
        assert_eq!(mt.at(2).unwrap().0, (&[102u64][..], &[20u64, 200u64][..]));

        // Remove middle entry preserving insertion order
        let (removed, _) = mt.remove(&[103]).expect("remove existing key");
        assert_eq!(removed.as_slice(), &[30, 300]);
        assert_eq!(mt.len(), 7);
        assert_eq!(mt.get_1x2(103), None);
        assert_eq!(mt.at(3).unwrap().0, (&[104u64][..], &[40u64, 400u64][..]));

        // Spill from flat1x2 to OrderedTable and insert 9th+ entries
        let mut heap_bytes = 7 * 24;
        assert!(mt.spill_to_table(&mut heap_bytes, 64 * 1024));
        assert!(!mt.is_flat1x2());
        assert_eq!(mt.len(), 7);
        assert_eq!(mt.get_1x2(104), Some([40, 400]));
        for i in 8u64..12 {
            assert!(mt.table.reserve_slots(mt.table.len() + 1, 4, &mut heap_bytes, 64 * 1024));
            mt.table.push_new_unchecked(SmallSlots::from_slice(&[100 + i]), SmallSlots::from_slice(&[i * 10, i * 100]));
        }
        assert_eq!(mt.len(), 11);
        assert_eq!(mt.get_1x2(111), Some([110, 1100]));

        // Equality between flat1x2 and general table with same entries
        let mut a = MultiTable::new_flat1x2();
        let mut b = MultiTable::new_general();
        for i in 0u64..3 {
            a.flat1x2[i as usize] = [i + 1, i + 10, i + 20];
            a.flat1x2_len = (i + 1) as u8;
            b.table.insert(SmallSlots::from_slice(&[i + 1]), SmallSlots::from_slice(&[i + 10, i + 20]));
        }
        assert!(a == b);
        assert!(b == a);
    }

    #[test]
    fn persistent_scalar_table_randomized_clone_put_remove_iter_reverse_differential() {
        use super::{PersistentScalarTable, ScalarTable};

        // Naive insertion-ordered oracle: Vec<(u64, u64)>.
        fn oracle_put(o: &mut Vec<(u64, u64)>, k: u64, v: u64) {
            if let Some(slot) = o.iter_mut().find(|(ek, _)| *ek == k) {
                slot.1 = v;
            } else {
                o.push((k, v));
            }
        }
        fn oracle_remove(o: &mut Vec<(u64, u64)>, k: u64) -> Option<u64> {
            o.iter().position(|(ek, _)| *ek == k).map(|i| o.remove(i).1)
        }
        fn assert_matches_oracle(t: &PersistentScalarTable, o: &[(u64, u64)]) {
            assert_eq!(t.len(), o.len());
            let fwd: Vec<(u64, u64)> = t.entries.iter().copied().collect();
            assert_eq!(fwd, o);
            // Reverse index lookup matches oracle in reverse order.
            for rev_i in 0..o.len() {
                let idx = o.len() - 1 - rev_i;
                assert_eq!(t.at(idx).unwrap().0, &o[idx]);
                assert_eq!(t.get(&o[idx].0), Some(&o[idx].1));
            }
        }

        let mut st = ScalarTable::new();
        let mut oracle: Vec<(u64, u64)> = Vec::new();
        for k in 0u64..48 {
            st.insert(k, k * 3 + 1);
            oracle.push((k, k * 3 + 1));
        }
        let mut live = PersistentScalarTable::from_scalar_table(st);
        let mut snapshots: Vec<(PersistentScalarTable, Vec<(u64, u64)>)> = Vec::new();
        let mut rng: u64 = 0x517cc1b727220a95;
        for step in 0..400u64 {
            rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            let op = (rng >> 60) % 10;
            let k = (rng >> 32) % 96;
            let v = step.wrapping_mul(17).wrapping_add(k);
            if op < 5 {
                if let Some(pos) = live.index.get(&k) {
                    assert!(live.entries.set_value(pos, v));
                } else {
                    live.insert_new(k, v);
                }
                oracle_put(&mut oracle, k, v);
            } else if op < 8 {
                let got = live.remove(&k).map(|(v, _)| v);
                let exp = oracle_remove(&mut oracle, k);
                assert_eq!(got, exp);
            } else if snapshots.len() < 12 {
                snapshots.push((live.clone(), oracle.clone()));
            }
            if step % 25 == 0 {
                assert_matches_oracle(&live, &oracle);
            }
        }
        assert_matches_oracle(&live, &oracle);
        for (snap, snap_oracle) in &snapshots {
            assert_matches_oracle(snap, snap_oracle);
        }
    }

    #[test]
    fn multi_table_shared_clone_isolation_and_reverse_order() {
        use super::{MultiTable, SmallSlots};
        use std::sync::Arc;

        let mut base = Arc::new(MultiTable::new_flat1x2());
        let mut oracle: Vec<(u64, [u64; 2])> = Vec::new();
        let mut heap_bytes = 0usize;
        for i in 0u64..6 {
            let mt = Arc::make_mut(&mut base);
            mt.flat1x2[i as usize] = [10 + i, i * 2, i * 3];
            mt.flat1x2_len = (i + 1) as u8;
            oracle.push((10 + i, [i * 2, i * 3]));
        }
        let snapshot = Arc::clone(&base);
        let snap_oracle = oracle.clone();

        // Mutate clone across spill boundary + remove + re-insert; snapshot must stay untouched.
        let mt = Arc::make_mut(&mut base);
        assert!(mt.spill_to_table(&mut heap_bytes, 128 * 1024));
        for i in 6u64..20 {
            assert!(mt.table.reserve_slots(mt.table.len() + 1, 4, &mut heap_bytes, 128 * 1024));
            mt.table.push_new_unchecked(SmallSlots::from_slice(&[10 + i]), SmallSlots::from_slice(&[i * 2, i * 3]));
            oracle.push((10 + i, [i * 2, i * 3]));
        }
        for k in [11u64, 15, 22] {
            let (removed, _) = mt.remove(&[k]).unwrap();
            let idx = oracle.iter().position(|(ek, _)| *ek == k).unwrap();
            let (_, exp) = oracle.remove(idx);
            assert_eq!(removed.as_slice(), &exp);
        }
        // Check reverse order on mutated clone and intact snapshot.
        assert_eq!(base.len(), oracle.len());
        for rev in 0..oracle.len() {
            let idx = oracle.len() - 1 - rev;
            let (k, v) = base.at(idx).unwrap().0;
            assert_eq!(k, &[oracle[idx].0]);
            assert_eq!(v, &oracle[idx].1);
        }
        assert_eq!(snapshot.len(), snap_oracle.len());
        for (idx, (ek, ev)) in snap_oracle.iter().enumerate() {
            assert_eq!(snapshot.get_1x2(*ek), Some(*ev));
            assert_eq!(snapshot.at(idx).unwrap().0, (&[*ek][..], &ev[..]));
        }
    }
}

type MapPoolBufs = (
    Vec<JitMap>,
    Vec<ScalarMapHeader>,
    Option<Arc<MultiTable>>,
);

thread_local! {
    static MAP_POOL: std::cell::RefCell<Option<MapPoolBufs>> =
        const { std::cell::RefCell::new(None) };
}

pub(super) fn take_pooled_maps() -> MapPoolBufs {
    MAP_POOL.with(|cell| {
        if let Some(mut bufs) = cell.borrow_mut().take() {
            bufs.0.clear();
            bufs.1.clear();
            bufs
        } else {
            (Vec::new(), Vec::new(), None)
        }
    })
}

pub(super) fn recycle_maps(
    maps: &mut Vec<JitMap>,
    headers: &mut Vec<ScalarMapHeader>,
    recycled_multi: &mut Option<Arc<MultiTable>>,
) {
    let mut spare = recycled_multi.take();
    if spare.is_none() {
        for m in maps.drain(..) {
            if let JitMap::Multi { mut entries, .. } = m {
                if let Some(table) = Arc::get_mut(&mut entries) {
                    if table.len() <= 64 {
                        table.clear_keep_cap();
                        spare = Some(entries);
                        break;
                    }
                }
            }
        }
    }
    maps.clear();
    headers.clear();
    if maps.capacity() == 0 && spare.is_none() {
        return;
    }
    if maps.capacity() > crate::hw_limits::max_pooled_maps() {
        return;
    }
    let taken_m = std::mem::take(maps);
    let taken_h = std::mem::take(headers);
    let _ = MAP_POOL.try_with(|cell| {
        let mut slot = cell.borrow_mut();
        if slot.as_ref().is_none_or(|b| b.0.capacity() < taken_m.capacity() || (b.2.is_none() && spare.is_some())) {
            *slot = Some((taken_m, taken_h, spare));
        }
    });
}
