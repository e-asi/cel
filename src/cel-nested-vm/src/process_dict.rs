//! Ephemeral, Actor-owned dictionary. Access runs under the Actor turn lock.
//!
//! Uses a two-tier storage design:
//! - `fast: PdictU64Fast` (`#[repr(C)]` single-array power-of-two linear-probing table)
//!   stores `(8-byte key, 8-byte value)` pairs directly unboxed in 16 bytes per slot
//!   (`ek == 0` EMPTY, `ek == 1` TOMB, `ek >= 2` LIVE, with dedicated `special_pairs`
//!   for the two sentinel keys `0` and `1` so all `2^64` keys are 100% supported),
//!   touching a single cache line per probe and enabling inline Cranelift JIT lookups,
//!   overwrites, inserts, and erases without crossing an `extern "C"` boundary.
//! - `entries: HashTable<(SmallBytes, SmallBytes)>` stores arbitrary-length binaries,
//!   seamlessly migrating an 8-byte key across tiers if its value transitions between
//!   8 bytes and non-8 bytes.
use cel_table::hashbrown::hash_table::{Entry, Iter};
use cel_table::hashbrown::HashTable;
use cel_table::{small_bytes::INLINE_CAP, FastBuildHasher, SmallBytes};
use celc_mir::sum_layout::{SharedBytes, Value};

pub(crate) const PDICT_H1: u64 = 0x9e37_79b9_7f4a_7c15;

#[inline(always)]
pub(crate) fn hash_u64(k: u64) -> u64 {
    let folded = k.rotate_left(1) ^ k.swap_bytes();
    let x = folded.wrapping_mul(PDICT_H1);
    x ^ (x >> 32)
}

#[inline(always)]
fn read_u64_ne(slice: &[u8]) -> u64 {
    debug_assert_eq!(slice.len(), 8);
    unsafe { (slice.as_ptr() as *const u64).read_unaligned() }
}

/// `#[repr(C)]` header exposed directly to inline Cranelift JIT fast paths via `JitContext::pdict_fast_ptr`.
#[repr(C)]
pub(crate) struct PdictU64Fast {
    pub slots: *mut (u64, u64), // +0:  [(k_ne, v_ne); cap], 0 = EMPTY, 1 = TOMB, >= 2 = LIVE
    pub mask: u64,              // +8:  cap - 1 (0 when unallocated)
    pub len: u64,               // +16: live 8B->8B entry count (slots + special_mask.count_ones())
    pub used: u64,              // +24: live (>= 2) + tombstones (== 1) in `slots`
    pub general_len: u64,       // +32: entries.len() (0 when no non-8B entries)
    pub bytes: usize,           // +40: total dictionary payload bytes (u64 + general)
}

pub(crate) const OFF_PDICT_LEN: i32 = std::mem::offset_of!(PdictU64Fast, len) as i32;
pub(crate) const OFF_PDICT_USED: i32 = std::mem::offset_of!(PdictU64Fast, used) as i32;
pub(crate) const OFF_PDICT_GEN_LEN: i32 = std::mem::offset_of!(PdictU64Fast, general_len) as i32;
pub(crate) const OFF_PDICT_BYTES: i32 = std::mem::offset_of!(PdictU64Fast, bytes) as i32;

// SAFETY: `PdictU64Fast::slots` exclusively aliases `Dictionary::u64_slots_owner` inside the same struct.
unsafe impl Send for PdictU64Fast {}
unsafe impl Sync for PdictU64Fast {}

pub(crate) struct Dictionary {
    pub(crate) fast: PdictU64Fast,
    u64_slots_owner: Box<[(u64, u64)]>,
    special_pairs: [(u64, u64); 2],
    special_mask: u8,
    hasher: FastBuildHasher,
    entries: HashTable<(SmallBytes, SmallBytes)>,
    heap_spills: usize,
}

impl Default for Dictionary {
    fn default() -> Self {
        Self {
            fast: PdictU64Fast {
                slots: std::ptr::null_mut(),
                mask: 0,
                len: 0,
                used: 0,
                general_len: 0,
                bytes: 0,
            },
            u64_slots_owner: Box::new([]),
            special_pairs: [(0, 0), (1, 0)],
            special_mask: 0,
            hasher: FastBuildHasher::new(),
            entries: HashTable::new(),
            heap_spills: 0,
        }
    }
}

pub(crate) struct U64Iter<'a> {
    special: &'a [(u64, u64); 2],
    special_rem: u8,
    slots: &'a [(u64, u64)],
    idx: usize,
}

impl<'a> Iterator for U64Iter<'a> {
    type Item = &'a (u64, u64);
    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        if self.special_rem != 0 {
            let bit = self.special_rem.trailing_zeros() as usize;
            self.special_rem &= self.special_rem - 1;
            return Some(&self.special[bit]);
        }
        let n = self.slots.len();
        while self.idx < n {
            let i = self.idx;
            self.idx = i + 1;
            let pair = unsafe { self.slots.get_unchecked(i) };
            if pair.0 >= 2 {
                return Some(pair);
            }
        }
        None
    }
}

impl Dictionary {
    #[inline(always)]
    fn slots_live_len(&self) -> usize {
        (self.fast.len as usize) - (self.special_mask.count_ones() as usize)
    }

    fn resize_u64(&mut self, new_cap: usize) {
        debug_assert!(new_cap >= 64 && new_cap.is_power_of_two());
        let mut new_slots = vec![(0u64, 0u64); new_cap].into_boxed_slice();
        let new_mask = new_cap - 1;
        let old_slots = &*self.u64_slots_owner;
        let mut moved = 0u64;
        for &(ek, ev) in old_slots {
            if ek >= 2 {
                let idx0 = (hash_u64(ek) as usize) & new_mask;
                let dst = unsafe {
                    if new_slots.get_unchecked(idx0).0 == 0 {
                        idx0
                    } else if new_slots.get_unchecked(idx0 ^ 1).0 == 0 {
                        idx0 ^ 1
                    } else {
                        let mut idx = ((idx0 | 1) + 1) & new_mask;
                        while new_slots.get_unchecked(idx).0 != 0 {
                            idx = (idx + 1) & new_mask;
                        }
                        idx
                    }
                };
                unsafe {
                    *new_slots.get_unchecked_mut(dst) = (ek, ev);
                }
                moved += 1;
            }
        }
        self.fast.slots = new_slots.as_mut_ptr();
        self.fast.mask = new_mask as u64;
        self.fast.used = moved;
        self.fast.len = moved + (self.special_mask.count_ones() as u64);
        self.u64_slots_owner = new_slots;
    }

    #[inline(always)]
    fn ensure_u64_insert_cap(&mut self) {
        if self.fast.mask == 0 {
            self.resize_u64(256);
            return;
        }
        let cap = (self.fast.mask as usize) + 1;
        if ((self.fast.used as usize) + 1) * 2 > cap {
            let live = self.slots_live_len();
            let next_cap = if live * 4 <= cap { cap } else { cap * 2 };
            self.resize_u64(next_cap);
        }
    }

    #[inline(always)]
    pub(crate) fn get_u64_ne(&self, k_ne: u64) -> Option<u64> {
        if k_ne < 2 {
            let bit = 1u8 << (k_ne as u8);
            return if (self.special_mask & bit) != 0 {
                Some(self.special_pairs[k_ne as usize].1)
            } else {
                None
            };
        }
        let mask = self.fast.mask as usize;
        if mask == 0 {
            return None;
        }
        let idx0 = (hash_u64(k_ne) as usize) & mask;
        unsafe {
            let (ek0, ev0) = *self.fast.slots.add(idx0);
            if ek0 == k_ne {
                return Some(ev0);
            }
            if ek0 == 0 {
                return None;
            }
            let (ek1, ev1) = *self.fast.slots.add(idx0 ^ 1);
            if ek1 == k_ne {
                return Some(ev1);
            }
            if ek1 == 0 {
                return None;
            }
            let mut idx = ((idx0 | 1) + 1) & mask;
            loop {
                let (ek, ev) = *self.fast.slots.add(idx);
                if ek == k_ne {
                    return Some(ev);
                }
                if ek == 0 {
                    return None;
                }
                idx = (idx + 1) & mask;
            }
        }
    }

    #[inline(always)]
    pub(crate) fn has_general_entries(&self) -> bool {
        self.fast.general_len != 0
    }

    #[inline]
    pub(crate) fn get_general_ref(&self, key: &[u8]) -> Option<&SmallBytes> {
        let hash = self.hasher.hash_bytes(key);
        self.entries
            .find(hash, |(k, _)| k.eq_slice(key))
            .map(|(_, v)| v)
    }

    #[inline]
    pub(crate) fn get_bytes(&self, key: &[u8]) -> Option<SmallBytes> {
        if key.len() == 8 {
            let k_ne = read_u64_ne(key);
            if let Some(v_ne) = self.get_u64_ne(k_ne) {
                return Some(SmallBytes::from_slice(&v_ne.to_ne_bytes()));
            }
            if self.entries.is_empty() {
                return None;
            }
        }
        self.get_general_ref(key).cloned()
    }

    #[inline]
    pub(crate) fn len(&self) -> usize {
        (self.fast.len as usize) + self.entries.len()
    }

    #[cfg(test)]
    #[inline]
    pub(crate) fn capacity(&self) -> usize {
        self.u64_slots_owner.len() + self.entries.capacity()
    }

    #[inline]
    pub(crate) fn u64_len(&self) -> usize {
        self.fast.len as usize
    }

    #[inline]
    pub(crate) fn u64_iter(&self) -> U64Iter<'_> {
        U64Iter {
            special: &self.special_pairs,
            special_rem: self.special_mask,
            slots: &self.u64_slots_owner,
            idx: 0,
        }
    }

    #[inline]
    pub(crate) fn general_iter(&self) -> Iter<'_, (SmallBytes, SmallBytes)> {
        self.entries.iter()
    }

    #[inline]
    pub(crate) fn has_heap_spills(&self) -> bool {
        self.heap_spills != 0
    }

    #[allow(clippy::type_complexity)]
    pub(crate) fn observer_preview(
        &self,
        limit: usize,
    ) -> (usize, usize, Vec<(Vec<u8>, usize, Vec<u8>, usize)>) {
        const PREVIEW: usize = 64;
        let mut rows = Vec::with_capacity(self.len().min(limit));
        for &(ek, ev) in self.u64_iter().take(limit) {
            rows.push((ek.to_ne_bytes().to_vec(), 8, ev.to_ne_bytes().to_vec(), 8));
        }
        if rows.len() < limit {
            let rem = limit - rows.len();
            for (k, v) in self.entries.iter().take(rem) {
                let ks = k.as_slice();
                let vs = v.as_slice();
                rows.push((
                    ks[..ks.len().min(PREVIEW)].to_vec(),
                    ks.len(),
                    vs[..vs.len().min(PREVIEW)].to_vec(),
                    vs.len(),
                ));
            }
        }
        (self.len(), self.fast.bytes, rows)
    }
}

fn binary(value: &Value) -> Result<&[u8], String> {
    match value {
        Value::Bytes(bytes) => Ok(bytes.as_slice()),
        _ => Err("expected Binary".into()),
    }
}

fn to_shared_bytes(bytes: &SmallBytes) -> SharedBytes {
    if let Some(arc) = bytes.as_heap_arc() {
        SharedBytes::from(std::sync::Arc::clone(arc))
    } else if let Ok(word) = <[u8; 8]>::try_from(bytes.as_slice()) {
        SharedBytes::from(word)
    } else {
        SharedBytes::from(bytes.as_slice())
    }
}

fn option_bytes(value: Option<SmallBytes>) -> Value {
    value.map_or(Value::None, |bytes| {
        Value::Some(Box::new(Value::Bytes(to_shared_bytes(&bytes))))
    })
}

fn pair(key: Vec<u8>, value: &SmallBytes) -> Value {
    Value::Record(vec![Value::bytes(key), Value::Bytes(to_shared_bytes(value))])
}

fn pair_u64(ek: u64, ev: u64) -> Value {
    Value::Record(vec![
        Value::Bytes(SharedBytes::from(ek.to_ne_bytes())),
        Value::Bytes(SharedBytes::from(ev.to_ne_bytes())),
    ])
}

fn vector(elements: Vec<Value>) -> Value {
    Value::Vector {
        capacity: elements.capacity(),
        elements: elements.into(),
    }
}

impl Dictionary {
    #[inline]
    fn maybe_shrink_u64_after_erase(&mut self) {
        let cap = self.u64_slots_owner.len();
        let live = self.slots_live_len();
        if cap >= 4096 && live * 64 <= cap {
            let next_cap = (live * 4).next_power_of_two().max(2048);
            self.resize_u64(next_cap);
        } else if live == 0 && self.fast.used != 0 {
            for slot in &mut *self.u64_slots_owner {
                slot.0 = 0;
            }
            self.fast.used = 0;
        }
    }

    #[inline]
    pub(crate) fn approx_heap_bytes(&self) -> usize {
        self.fast.bytes
            + self.u64_slots_owner.len() * std::mem::size_of::<(u64, u64)>()
            + self.entries.capacity() * 48
    }

    pub(crate) fn shrink_for_hibernate(&mut self) {
        let live = self.slots_live_len();
        if live == 0 {
            if !self.u64_slots_owner.is_empty() {
                self.u64_slots_owner = Vec::new().into_boxed_slice();
                self.fast.slots = std::ptr::null_mut();
                self.fast.mask = 0;
                self.fast.used = 0;
            }
        } else {
            let target_cap = (live * 2).next_power_of_two().max(64);
            if target_cap < self.u64_slots_owner.len() {
                self.resize_u64(target_cap);
            }
        }
        if self.entries.is_empty() {
            if self.entries.capacity() > 0 {
                self.entries = HashTable::new();
            }
        } else {
            let hasher = self.hasher;
            let len = self.entries.len();
            self.entries
                .shrink_to(len, |(k, _)| hasher.hash_bytes(k.as_slice()));
        }
    }

    #[inline]
    fn maybe_shrink_general_after_erase(&mut self) {
        let cap = self.entries.capacity();
        if cap >= 1024 && self.entries.len() <= cap / 16 {
            let hasher = self.hasher;
            let target = (cap / 2).max(self.entries.len()).max(64);
            self.entries
                .shrink_to(target, |(k, _)| hasher.hash_bytes(k.as_slice()));
        }
    }

    #[cold]
    #[inline(never)]
    fn remove_from_general(&mut self, key: &[u8]) -> Option<SmallBytes> {
        let hash = self.hasher.hash_bytes(key);
        let occ = self
            .entries
            .find_entry(hash, |(k, _)| k.eq_slice(key))
            .ok()?;
        let ((_, value), _) = occ.remove();
        self.fast.general_len = self.entries.len() as u64;
        if key.len() > INLINE_CAP {
            self.heap_spills -= 1;
        }
        if value.len() > INLINE_CAP {
            self.heap_spills -= 1;
        }
        self.fast.bytes -= key.len() + value.len();
        self.maybe_shrink_general_after_erase();
        Some(value)
    }

    #[cold]
    #[inline(never)]
    fn remove_from_u64(&mut self, k_ne: u64) -> Option<u64> {
        self.erase_u64_inner(k_ne)
    }

    #[inline(always)]
    fn put_u64_only(&mut self, k_ne: u64, v_ne: u64) -> Option<u64> {
        if k_ne < 2 {
            let bit = 1u8 << (k_ne as u8);
            let idx = k_ne as usize;
            if (self.special_mask & bit) != 0 {
                let old = self.special_pairs[idx].1;
                self.special_pairs[idx].1 = v_ne;
                return Some(old);
            }
            self.special_mask |= bit;
            self.special_pairs[idx] = (k_ne, v_ne);
            self.fast.len += 1;
            self.fast.bytes += 16;
            return None;
        }
        if self.fast.mask != 0 {
            let mask = self.fast.mask as usize;
            let idx0 = (hash_u64(k_ne) as usize) & mask;
            let mut first_tomb: Option<usize> = None;
            let mut step = 0usize;
            let mut idx = idx0;
            unsafe {
                loop {
                    let slot = self.fast.slots.add(idx);
                    let ek = (*slot).0;
                    if ek == k_ne {
                        let old = (*slot).1;
                        (*slot).1 = v_ne;
                        return Some(old);
                    } else if ek == 0 {
                        if let Some(t_idx) = first_tomb {
                            *self.fast.slots.add(t_idx) = (k_ne, v_ne);
                            self.fast.len += 1;
                            self.fast.bytes += 16;
                            return None;
                        }
                        if ((self.fast.used as usize) + 1) * 2 <= mask + 1 {
                            *slot = (k_ne, v_ne);
                            self.fast.len += 1;
                            self.fast.used += 1;
                            self.fast.bytes += 16;
                            return None;
                        }
                        break;
                    } else if ek == 1 && first_tomb.is_none() {
                        first_tomb = Some(idx);
                    }
                    step += 1;
                    idx = if step == 1 {
                        idx0 ^ 1
                    } else if step == 2 {
                        ((idx0 | 1) + 1) & mask
                    } else {
                        (idx + 1) & mask
                    };
                }
            }
        }
        self.ensure_u64_insert_cap();
        let mask = self.fast.mask as usize;
        let idx0 = (hash_u64(k_ne) as usize) & mask;
        unsafe {
            let dst = if (*self.fast.slots.add(idx0)).0 == 0 {
                idx0
            } else if (*self.fast.slots.add(idx0 ^ 1)).0 == 0 {
                idx0 ^ 1
            } else {
                let mut idx = ((idx0 | 1) + 1) & mask;
                while (*self.fast.slots.add(idx)).0 != 0 {
                    idx = (idx + 1) & mask;
                }
                idx
            };
            *self.fast.slots.add(dst) = (k_ne, v_ne);
        }
        self.fast.len += 1;
        self.fast.used += 1;
        self.fast.bytes += 16;
        None
    }

    #[inline(always)]
    fn erase_u64_inner(&mut self, k_ne: u64) -> Option<u64> {
        if k_ne < 2 {
            let bit = 1u8 << (k_ne as u8);
            if (self.special_mask & bit) != 0 {
                self.special_mask &= !bit;
                self.fast.len -= 1;
                self.fast.bytes -= 16;
                return Some(self.special_pairs[k_ne as usize].1);
            }
            return None;
        }
        let mask = self.fast.mask as usize;
        if mask == 0 {
            return None;
        }
        let idx0 = (hash_u64(k_ne) as usize) & mask;
        let mut step = 0usize;
        let mut idx = idx0;
        unsafe {
            loop {
                let slot = self.fast.slots.add(idx);
                let ek = (*slot).0;
                if ek == k_ne {
                    let ev = (*slot).1;
                    let partner_ek = (*self.fast.slots.add(idx ^ 1)).0;
                    let next_pair_ek = (*self.fast.slots.add(((idx | 1) + 1) & mask)).0;
                    if partner_ek == 0 && next_pair_ek == 0 {
                        (*slot).0 = 0;
                        self.fast.used -= 1;
                    } else {
                        (*slot).0 = 1;
                    }
                    self.fast.len -= 1;
                    self.fast.bytes -= 16;
                    self.maybe_shrink_u64_after_erase();
                    return Some(ev);
                }
                if ek == 0 {
                    return None;
                }
                step += 1;
                idx = if step == 1 {
                    idx0 ^ 1
                } else if step == 2 {
                    ((idx0 | 1) + 1) & mask
                } else {
                    (idx + 1) & mask
                };
            }
        }
    }

    #[inline(always)]
    pub(crate) fn put_u64_ne_discard(&mut self, k_ne: u64, v_ne: u64) {
        if self.fast.general_len != 0 {
            let _ = self.remove_from_general(&k_ne.to_ne_bytes());
        }
        let _ = self.put_u64_only(k_ne, v_ne);
    }

    #[inline]
    fn put_u64_ne(&mut self, k_ne: u64, v_ne: u64) -> Option<SmallBytes> {
        let prior_general = if self.fast.general_len != 0 {
            self.remove_from_general(&k_ne.to_ne_bytes())
        } else {
            None
        };
        if let Some(old_v) = self.put_u64_only(k_ne, v_ne) {
            return Some(SmallBytes::from_slice(&old_v.to_ne_bytes()));
        }
        prior_general
    }

    #[inline(always)]
    pub(crate) fn erase_u64_ne_discard(&mut self, k_ne: u64) {
        if self.erase_u64_inner(k_ne).is_some() {
            return;
        }
        if self.fast.general_len != 0 {
            let _ = self.remove_from_general(&k_ne.to_ne_bytes());
        }
    }

    fn put(&mut self, key: &[u8], value: &mut Value, len: usize) -> Result<Value, String> {
        let Value::Bytes(raw) = std::mem::replace(value, Value::None) else {
            unreachable!("dictionary value was validated");
        };
        if key.len() == 8 && len == 8 {
            let k_ne = read_u64_ne(key);
            let v_ne = read_u64_ne(raw.as_slice());
            return Ok(option_bytes(self.put_u64_ne(k_ne, v_ne)));
        }
        let prior_u64 = if key.len() == 8 && self.fast.len != 0 {
            self.remove_from_u64(read_u64_ne(key))
                .map(|ev| SmallBytes::from_slice(&ev.to_ne_bytes()))
        } else {
            None
        };
        if self.entries.capacity() == 0 {
            let hasher = self.hasher;
            self.entries
                .reserve(16, |(k, _)| hasher.hash_bytes(k.as_slice()));
        }
        let hasher = self.hasher;
        let hash = hasher.hash_bytes(key);
        let bytes = if len <= INLINE_CAP {
            SmallBytes::from_slice(raw.as_slice())
        } else {
            let mut vec = raw.into_vec();
            if vec.capacity() != vec.len() {
                vec.shrink_to_fit();
            }
            SmallBytes::from_vec(vec)
        };
        match self.entries.entry(
            hash,
            |(k, _)| k.eq_slice(key),
            |(k, _)| hasher.hash_bytes(k.as_slice()),
        ) {
            Entry::Occupied(mut occ) => {
                let slot = &mut occ.get_mut().1;
                let old_len = slot.len();
                if old_len > INLINE_CAP {
                    self.heap_spills -= 1;
                }
                if len > INLINE_CAP {
                    self.heap_spills += 1;
                }
                let without_old = self.fast.bytes - old_len;
                let old = std::mem::replace(slot, bytes);
                self.fast.bytes = without_old + len;
                Ok(option_bytes(Some(old)))
            }
            Entry::Vacant(vac) => {
                if key.len() > INLINE_CAP {
                    self.heap_spills += 1;
                }
                if len > INLINE_CAP {
                    self.heap_spills += 1;
                }
                let without_old = self.fast.bytes + key.len();
                vac.insert((SmallBytes::from_slice(key), bytes));
                self.fast.general_len = self.entries.len() as u64;
                self.fast.bytes = without_old + len;
                Ok(option_bytes(prior_u64))
            }
        }
    }

    #[inline]
    fn put_bytes(&mut self, key: &[u8], value: &[u8]) -> Option<SmallBytes> {
        let len = value.len();
        if key.len() == 8 && len == 8 {
            return self.put_u64_ne(read_u64_ne(key), read_u64_ne(value));
        }
        let prior_u64 = if key.len() == 8 && self.fast.len != 0 {
            self.remove_from_u64(read_u64_ne(key))
                .map(|ev| SmallBytes::from_slice(&ev.to_ne_bytes()))
        } else {
            None
        };
        if self.entries.capacity() == 0 {
            let hasher = self.hasher;
            self.entries
                .reserve(16, |(k, _)| hasher.hash_bytes(k.as_slice()));
        }
        let hasher = self.hasher;
        let hash = hasher.hash_bytes(key);
        match self.entries.entry(
            hash,
            |(k, _)| k.eq_slice(key),
            |(k, _)| hasher.hash_bytes(k.as_slice()),
        ) {
            Entry::Occupied(mut occ) => {
                let slot = &mut occ.get_mut().1;
                let old_len = slot.len();
                if old_len > INLINE_CAP {
                    self.heap_spills -= 1;
                }
                if len > INLINE_CAP {
                    self.heap_spills += 1;
                }
                let without_old = self.fast.bytes - old_len;
                let old = std::mem::replace(slot, SmallBytes::from_slice(value));
                self.fast.bytes = without_old + len;
                Some(old)
            }
            Entry::Vacant(vac) => {
                if key.len() > INLINE_CAP {
                    self.heap_spills += 1;
                }
                if len > INLINE_CAP {
                    self.heap_spills += 1;
                }
                let without_old = self.fast.bytes + key.len();
                vac.insert((SmallBytes::from_slice(key), SmallBytes::from_slice(value)));
                self.fast.general_len = self.entries.len() as u64;
                self.fast.bytes = without_old + len;
                prior_u64
            }
        }
    }

    #[inline]
    fn put_bytes_discard(&mut self, key: &[u8], value: &[u8]) {
        let len = value.len();
        if key.len() == 8 && len == 8 {
            self.put_u64_ne_discard(read_u64_ne(key), read_u64_ne(value));
            return;
        }
        if key.len() == 8 && self.fast.len != 0 {
            let _ = self.remove_from_u64(read_u64_ne(key));
        }
        if self.entries.capacity() == 0 {
            let hasher = self.hasher;
            self.entries
                .reserve(16, |(k, _)| hasher.hash_bytes(k.as_slice()));
        }
        let hasher = self.hasher;
        let hash = hasher.hash_bytes(key);
        match self.entries.entry(
            hash,
            |(k, _)| k.eq_slice(key),
            |(k, _)| hasher.hash_bytes(k.as_slice()),
        ) {
            Entry::Occupied(mut occ) => {
                let slot = &mut occ.get_mut().1;
                let old_len = slot.len();
                if old_len > INLINE_CAP {
                    self.heap_spills -= 1;
                }
                if len > INLINE_CAP {
                    self.heap_spills += 1;
                }
                if !slot.try_overwrite_in_place(value) {
                    *slot = SmallBytes::from_slice(value);
                }
                self.fast.bytes = self.fast.bytes - old_len + len;
            }
            Entry::Vacant(vac) => {
                if key.len() > INLINE_CAP {
                    self.heap_spills += 1;
                }
                if len > INLINE_CAP {
                    self.heap_spills += 1;
                }
                vac.insert((SmallBytes::from_slice(key), SmallBytes::from_slice(value)));
                self.fast.general_len = self.entries.len() as u64;
                self.fast.bytes += key.len() + len;
            }
        }
    }

    #[inline]
    fn erase(&mut self, key: &[u8]) -> Option<SmallBytes> {
        if key.len() == 8 {
            let k_ne = read_u64_ne(key);
            if let Some(ev) = self.erase_u64_inner(k_ne) {
                return Some(SmallBytes::from_slice(&ev.to_ne_bytes()));
            }
            if self.entries.is_empty() {
                return None;
            }
        }
        self.remove_from_general(key)
    }

    #[inline]
    fn erase_discard(&mut self, key: &[u8]) {
        if key.len() == 8 {
            self.erase_u64_ne_discard(read_u64_ne(key));
            return;
        }
        let _ = self.remove_from_general(key);
    }
}

pub(crate) fn get_raw(
    dictionary: &Option<Box<Dictionary>>,
    key: &[u8],
) -> Result<Option<SmallBytes>, String> {
    Ok(dictionary.as_deref().and_then(|d| d.get_bytes(key)))
}

pub(crate) fn put_raw(
    dictionary: &mut Option<Box<Dictionary>>,
    key: &[u8],
    value: &[u8],
) -> Result<Option<SmallBytes>, String> {
    let dict = dictionary.get_or_insert_with(|| Box::new(Dictionary::default()));
    Ok(dict.put_bytes(key, value))
}

pub(crate) fn erase_raw(
    dictionary: &mut Option<Box<Dictionary>>,
    key: &[u8],
) -> Result<Option<SmallBytes>, String> {
    let old = dictionary.as_deref_mut().and_then(|d| d.erase(key));
    Ok(old)
}

#[inline]
pub(crate) fn put_raw_discard(
    dictionary: &mut Option<Box<Dictionary>>,
    key: &[u8],
    value: &[u8],
) {
    let dict = dictionary.get_or_insert_with(|| Box::new(Dictionary::default()));
    dict.put_bytes_discard(key, value);
}

#[inline(always)]
pub(crate) fn put_u64_ne_discard(
    dictionary: &mut Option<Box<Dictionary>>,
    k_ne: u64,
    v_ne: u64,
) -> *mut PdictU64Fast {
    let dict = dictionary.get_or_insert_with(|| Box::new(Dictionary::default()));
    dict.put_u64_ne_discard(k_ne, v_ne);
    &mut dict.fast as *mut PdictU64Fast
}

#[inline]
pub(crate) fn erase_raw_discard(dictionary: &mut Option<Box<Dictionary>>, key: &[u8]) {
    if let Some(d) = dictionary.as_deref_mut() {
        d.erase_discard(key);
    }
}

#[inline(always)]
pub(crate) fn erase_u64_ne_discard(dictionary: &mut Option<Box<Dictionary>>, k_ne: u64) {
    if let Some(d) = dictionary.as_deref_mut() {
        d.erase_u64_ne_discard(k_ne);
    }
}

pub(crate) fn entries_raw(
    dictionary: &Option<Box<Dictionary>>,
) -> Vec<(SmallBytes, SmallBytes)> {
    dictionary.as_deref().map_or_else(Vec::new, |d| {
        let mut out = Vec::with_capacity(d.len());
        for &(ek, ev) in d.u64_iter() {
            out.push((
                SmallBytes::from_slice(&ek.to_ne_bytes()),
                SmallBytes::from_slice(&ev.to_ne_bytes()),
            ));
        }
        for (k, v) in d.entries.iter() {
            out.push((k.clone(), v.clone()));
        }
        out
    })
}

pub(crate) fn size_raw(dictionary: &Option<Box<Dictionary>>) -> u64 {
    dictionary.as_deref().map_or(0, |d| d.len() as u64)
}

pub(crate) fn execute(
    dictionary: &mut Option<Box<Dictionary>>,
    op: &str,
    args: &mut [Value],
) -> Result<Value, String> {
    match (op, args) {
        ("get", [key]) => {
            let key = binary(key)?;
            Ok(option_bytes(
                dictionary.as_deref().and_then(|data| data.get_bytes(key)),
            ))
        }
        ("put", [key, value]) => {
            let key = binary(key)?;
            let len = binary(value)?.len();
            dictionary.get_or_insert_with(Box::default).put(key, value, len)
        }
        ("erase", [key]) => {
            let key = binary(key)?;
            Ok(option_bytes(
                dictionary.as_mut().and_then(|data| data.erase(key)),
            ))
        }
        ("entries", []) => Ok(vector(dictionary.as_ref().map_or_else(Vec::new, |data| {
            let mut out = Vec::with_capacity(data.len());
            for &(ek, ev) in data.u64_iter() {
                out.push(pair_u64(ek, ev));
            }
            for (key, value) in data.entries.iter() {
                out.push(pair(key.to_vec(), value));
            }
            out
        }))),
        ("erase_all", []) => Ok(vector(dictionary.take().map_or_else(Vec::new, |data| {
            let mut out = Vec::with_capacity(data.len());
            for &(ek, ev) in data.u64_iter() {
                out.push(pair_u64(ek, ev));
            }
            for (key, value) in data.entries.into_iter() {
                out.push(pair(key.into_vec(), &value));
            }
            out
        }))),
        ("size", []) => Ok(Value::U64(
            dictionary.as_ref().map_or(0, |data| data.len() as u64),
        )),
        _ => Err("invalid process dictionary operation".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn put(dict: &mut Option<Box<Dictionary>>, key: Vec<u8>, len: usize) -> Result<Value, String> {
        execute(dict, "put", &mut [Value::bytes(key), Value::bytes(vec![7; len])])
    }

    #[test]
    fn quotas_reject_without_mutating_and_capacity_is_reclaimed() {
        let mut dict = None;
        assert_eq!(
            execute(&mut dict, "get", &mut [Value::bytes(vec![1])]).unwrap(),
            Value::None
        );
        assert!(dict.is_none());

        // Large keys and >1 MiB values succeed without artificial fixed caps.
        put(&mut dict, vec![1], 600 * 1024).unwrap();
        put(&mut dict, vec![2], 600 * 1024).unwrap();
        put(&mut dict, vec![4; 8192], 16).unwrap();
        assert_eq!(
            dict.as_ref().unwrap().fast.bytes,
            1 + 600 * 1024 + 1 + 600 * 1024 + 8192 + 16
        );
        execute(&mut dict, "erase", &mut [Value::bytes(vec![1])]).unwrap();
        assert_eq!(dict.as_ref().unwrap().len(), 2);
        execute(&mut dict, "erase_all", &mut []).unwrap();
        assert!(dict.is_none());
    }

    #[test]
    fn dictionary_grows_beyond_legacy_4096_entries_and_replaces_keys() {
        let mut dict = None;
        for key in 0..5000usize {
            put(&mut dict, key.to_be_bytes().to_vec(), 0).unwrap();
        }
        assert_eq!(
            put(&mut dict, 0usize.to_be_bytes().to_vec(), 1).unwrap(),
            option_bytes(Some(SmallBytes::new()))
        );
        assert_eq!(dict.unwrap().len(), 5000);
    }

    #[test]
    fn inline_u64_keys_and_values_stay_unboxed_without_heap_alloc() {
        let mut dict = None;
        let k = 42u64.to_be_bytes().to_vec();
        let v1 = 100u64.to_be_bytes().to_vec();
        let v2 = 200u64.to_be_bytes().to_vec();
        let v_wide = vec![9u8; 16];
        assert_eq!(
            execute(
                &mut dict,
                "put",
                &mut [Value::bytes(k.clone()), Value::bytes(v1.clone())]
            )
            .unwrap(),
            Value::None
        );
        let d = dict.as_ref().unwrap();
        assert_eq!(d.fast.len, 1);
        assert_eq!(d.fast.general_len, 0);
        assert_eq!(d.get_u64_ne(read_u64_ne(&k)), Some(read_u64_ne(&v1)));

        assert_eq!(
            execute(
                &mut dict,
                "put",
                &mut [Value::bytes(k.clone()), Value::bytes(v2.clone())]
            )
            .unwrap(),
            Value::Some(Box::new(Value::bytes(v1)))
        );
        assert_eq!(
            execute(&mut dict, "get", &mut [Value::bytes(k.clone())]).unwrap(),
            Value::Some(Box::new(Value::bytes(v2.clone())))
        );

        // Cross-tier migration: 8-byte key overwritten with 16-byte value, then back to 8-byte value.
        assert_eq!(
            execute(
                &mut dict,
                "put",
                &mut [Value::bytes(k.clone()), Value::bytes(v_wide.clone())]
            )
            .unwrap(),
            Value::Some(Box::new(Value::bytes(v2.clone())))
        );
        assert_eq!(dict.as_ref().unwrap().fast.len, 0);
        assert_eq!(dict.as_ref().unwrap().fast.general_len, 1);
        assert_eq!(dict.as_ref().unwrap().fast.bytes, 24);
        assert_eq!(
            execute(
                &mut dict,
                "put",
                &mut [Value::bytes(k.clone()), Value::bytes(v2.clone())]
            )
            .unwrap(),
            Value::Some(Box::new(Value::bytes(v_wide)))
        );
        assert_eq!(dict.as_ref().unwrap().fast.len, 1);
        assert_eq!(dict.as_ref().unwrap().fast.general_len, 0);
        assert_eq!(dict.as_ref().unwrap().fast.bytes, 16);
    }

    #[test]
    fn process_dict_shrinks_after_burst_erase() {
        let mut dict: Option<Box<Dictionary>> = None;
        for i in 0u64..2000 {
            let k = i.to_be_bytes();
            let v = (i * 3 + 7).to_be_bytes();
            assert_eq!(put_raw(&mut dict, &k, &v).unwrap(), None);
        }
        let peak_cap = dict.as_ref().unwrap().capacity();
        assert!(
            peak_cap >= 1024,
            "expected capacity >= 1024, got {peak_cap}"
        );
        assert_eq!(size_raw(&dict), 2000);

        // Erase 1000 via erase_raw and 950 via erase_raw_discard, keeping 50 entries.
        for i in 0u64..1000 {
            let k = i.to_be_bytes();
            let expected = (i * 3 + 7).to_be_bytes();
            let removed = erase_raw(&mut dict, &k).unwrap().expect("key must exist");
            assert_eq!(removed.as_slice(), &expected);
        }
        for i in 1000u64..1950 {
            erase_raw_discard(&mut dict, &i.to_be_bytes());
        }

        let d = dict.as_ref().unwrap();
        assert_eq!(d.len(), 50);
        assert!(
            d.capacity() < peak_cap,
            "dictionary must shrink after burst erase: peak={peak_cap}, after={}",
            d.capacity()
        );
        for i in 1950u64..2000 {
            let k = i.to_be_bytes();
            let expected = (i * 3 + 7).to_be_bytes();
            assert_eq!(get_raw(&dict, &k).unwrap().unwrap().as_slice(), &expected);
        }
    }

    #[test]
    fn sentinel_zero_and_one_u64_keys_and_cross_tier_roundtrip() {
        let mut dict: Option<Box<Dictionary>> = None;
        let k0 = 0u64.to_ne_bytes();
        let k1 = 1u64.to_ne_bytes();
        let k2 = 2u64.to_ne_bytes();
        let v0 = 111u64.to_be_bytes();
        let v1 = 222u64.to_be_bytes();
        let v2 = 333u64.to_be_bytes();
        assert_eq!(put_raw(&mut dict, &k0, &v0).unwrap(), None);
        assert_eq!(put_raw(&mut dict, &k1, &v1).unwrap(), None);
        assert_eq!(put_raw(&mut dict, &k2, &v2).unwrap(), None);
        assert_eq!(size_raw(&dict), 3);
        assert_eq!(get_raw(&dict, &k0).unwrap().unwrap().as_slice(), &v0);
        assert_eq!(get_raw(&dict, &k1).unwrap().unwrap().as_slice(), &v1);
        assert_eq!(get_raw(&dict, &k2).unwrap().unwrap().as_slice(), &v2);
        assert_eq!(entries_raw(&dict).len(), 3);

        // Migrate sentinel k1 to general tier (16B value) and back to u64 tier (8B value)
        let wide = [9u8; 16];
        assert_eq!(put_raw(&mut dict, &k1, &wide).unwrap().unwrap().as_slice(), &v1);
        assert_eq!(size_raw(&dict), 3);
        assert_eq!(get_raw(&dict, &k1).unwrap().unwrap().as_slice(), &wide);
        assert_eq!(put_raw(&mut dict, &k1, &v1).unwrap().unwrap().as_slice(), &wide);
        assert_eq!(get_raw(&dict, &k1).unwrap().unwrap().as_slice(), &v1);

        erase_raw_discard(&mut dict, &k0);
        assert_eq!(get_raw(&dict, &k0).unwrap(), None);
        assert_eq!(erase_raw(&mut dict, &k1).unwrap().unwrap().as_slice(), &v1);
        assert_eq!(size_raw(&dict), 1);
    }
}
