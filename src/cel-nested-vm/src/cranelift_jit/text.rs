//! Managed `String` (`Text` / `HeapText`) arena runtime helpers for Tier 1 Cranelift JIT.
//!
//! Pillar 8 (#12, P0-8, P1-1):
//! - Exponential chunked fixed-address pool `chunks: Vec<Box<[CowText]>>` (`size_of::<TextArena>() == 32`):
//!   allocated chunks never reallocate or move in memory, eliminating dangling raw pointer UAF when
//!   `ctx.texts` grows while `&str` slices or `text_fast_ptr` are live.
//! - `CowText::Inline` stores `<= 23`-byte UTF-8 strings inline with zero heap allocation.
//! - `CowText::Shared { arc, start, end }` supports $O(1)$ zero-copy substring slicing and cloning.

use std::sync::Arc;

pub(super) const INLINE_TEXT_CAP: usize = 23;
const FIRST_CHUNK_LEN: usize = 8;
const FIRST_CHUNK_SHIFT: u32 = 3;

#[derive(Clone)]
pub enum CowText {
    Empty,
    Inline {
        len: u8,
        buf: [u8; INLINE_TEXT_CAP],
    },
    Owned(String),
    Shared {
        arc: Arc<String>,
        start: u32,
        end: u32,
    },
}

impl Default for CowText {
    #[inline]
    fn default() -> Self {
        Self::Empty
    }
}

impl CowText {
    #[inline]
    pub(crate) fn from_inline_str(s: &str) -> Self {
        debug_assert!(s.len() <= INLINE_TEXT_CAP);
        let mut buf = [0u8; INLINE_TEXT_CAP];
        buf[..s.len()].copy_from_slice(s.as_bytes());
        Self::Inline {
            len: s.len() as u8,
            buf,
        }
    }

    #[inline]
    pub(crate) fn as_str(&self) -> &str {
        match self {
            Self::Empty => "",
            Self::Inline { len, buf } => unsafe {
                std::str::from_utf8_unchecked(&buf[..usize::from(*len)])
            },
            Self::Owned(s) => s.as_str(),
            Self::Shared { arc, start, end } => unsafe {
                arc.as_str().get_unchecked((*start as usize)..(*end as usize))
            },
        }
    }

    #[inline]
    fn len_and_cap(&self) -> (usize, usize) {
        match self {
            Self::Empty => (0, 0),
            Self::Inline { len, .. } => {
                let l = usize::from(*len);
                (l, l)
            }
            Self::Owned(s) => (s.len(), s.capacity()),
            Self::Shared { arc, start, end } => {
                let l = (*end as usize).saturating_sub(*start as usize);
                let cap = if *start == 0 && (*end as usize) == arc.len() {
                    arc.capacity()
                } else {
                    l
                };
                (l, cap)
            }
        }
    }

    #[inline]
    fn get_mut_unique(&mut self) -> Option<&mut String> {
        match self {
            Self::Owned(s) => Some(s),
            Self::Shared { arc, start, end }
                if *start == 0 && (*end as usize) == arc.len() =>
            {
                Arc::get_mut(arc)
            }
            _ => None,
        }
    }

    #[inline]
    fn unique_capacity(&self) -> usize {
        match self {
            Self::Empty | Self::Inline { .. } => 0,
            Self::Owned(s) => s.capacity(),
            Self::Shared { arc, .. } if Arc::strong_count(arc) == 1 => arc.capacity(),
            Self::Shared { .. } => 0,
        }
    }

    #[inline]
    fn retained_capacity(&self) -> usize {
        match self {
            Self::Empty | Self::Inline { .. } => 0,
            Self::Owned(s) => s.capacity(),
            Self::Shared { arc, start, end } => {
                if *start == 0 && (*end as usize) == arc.len() {
                    arc.capacity()
                } else {
                    (*end as usize).saturating_sub(*start as usize)
                }
            }
        }
    }

    /// Copy-on-write mutable access with fallible allocation and budget check.
    #[inline]
    fn make_mut_checked(
        &mut self,
        extra_cap: usize,
        max_extra_budget: usize,
    ) -> Result<(&mut String, usize), u32> {
        let mut cow_extra = 0usize;
        match self {
            Self::Owned(_) => {}
            Self::Empty => {
                let mut s = String::new();
                if extra_cap > 0 {
                    if extra_cap > max_extra_budget || s.try_reserve(extra_cap).is_err() {
                        return Err(FAULT_MEMORY);
                    }
                    cow_extra = s.capacity();
                }
                *self = Self::Owned(s);
            }
            Self::Inline { len, buf } => {
                let cur_len = usize::from(*len);
                let needed_cap = cur_len.saturating_add(extra_cap);
                if needed_cap > max_extra_budget {
                    return Err(FAULT_MEMORY);
                }
                let target_cap = if extra_cap > 0 {
                    cur_len
                        .saturating_mul(2)
                        .max(needed_cap)
                        .min(max_extra_budget)
                } else {
                    needed_cap
                };
                let mut s = String::new();
                if target_cap > 0 && s.try_reserve(target_cap).is_err() {
                    return Err(FAULT_MEMORY);
                }
                let slice = unsafe { std::str::from_utf8_unchecked(&buf[..cur_len]) };
                s.push_str(slice);
                cow_extra = s.capacity();
                *self = Self::Owned(s);
            }
            Self::Shared { arc, start, end } => {
                let st = *start as usize;
                let en = *end as usize;
                if st == 0 && en == arc.len() && Arc::strong_count(arc) == 1 {
                    match std::mem::replace(self, Self::Empty) {
                        Self::Shared { arc, .. } => match Arc::try_unwrap(arc) {
                            Ok(owned) => *self = Self::Owned(owned),
                            Err(arc) => {
                                *self = Self::Shared {
                                    start: 0,
                                    end: arc.len() as u32,
                                    arc,
                                };
                                return Err(FAULT_INVALID_VALUE);
                            }
                        },
                        other => *self = other,
                    }
                } else {
                    let cur_len = en - st;
                    let needed_cap = cur_len.saturating_add(extra_cap);
                    if needed_cap > max_extra_budget {
                        return Err(FAULT_MEMORY);
                    }
                    let target_cap = if extra_cap > 0 {
                        cur_len
                            .saturating_mul(2)
                            .max(needed_cap)
                            .min(max_extra_budget)
                    } else {
                        needed_cap
                    };
                    let mut cloned = String::new();
                    if target_cap > 0 && cloned.try_reserve(target_cap).is_err() {
                        return Err(FAULT_MEMORY);
                    }
                    cloned.push_str(&arc.as_str()[st..en]);
                    cow_extra = cloned.capacity();
                    *self = Self::Owned(cloned);
                }
            }
        }
        match self {
            Self::Owned(s) => Ok((s, cow_extra)),
            _ => Err(FAULT_INVALID_VALUE),
        }
    }
}

/// Exponentially chunked fixed-address string arena (`size_of::<TextArena>() == 32`).
/// Chunk `c` holds `8 << c` slots (`8, 16, 32, 64, ...`); once allocated, a chunk's
/// `Box<[CowText]>` never moves in memory (P0-8).
#[derive(Default)]
pub struct TextArena {
    chunks: Vec<Box<[CowText]>>,
    pub(in crate::cranelift_jit) len_cached: usize,
}

const _: () = assert!(std::mem::size_of::<TextArena>() == 32);

impl TextArena {
    #[inline]
    pub fn new() -> Self {
        Self {
            chunks: Vec::new(),
            len_cached: 0,
        }
    }

    #[inline(always)]
    fn locate(idx: usize) -> (usize, usize) {
        let biased = idx + FIRST_CHUNK_LEN;
        let msb = usize::BITS - 1 - biased.leading_zeros();
        let chunk = (msb - FIRST_CHUNK_SHIFT) as usize;
        let offset = biased - (FIRST_CHUNK_LEN << chunk);
        (chunk, offset)
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.len_cached
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len_cached == 0
    }

    #[inline]
    pub fn clear(&mut self) {
        if self.len_cached == 0 {
            return;
        }
        let n = self.len_cached;
        for idx in 0..n {
            let (c, off) = Self::locate(idx);
            self.chunks[c][off] = CowText::Empty;
        }
        self.len_cached = 0;
        // Retain at most chunk 0 (8 slots) across resets so pooled JitContexts avoid chunk churn.
        if self.chunks.len() > 1 {
            self.chunks.truncate(1);
        }
    }

    /// Release all trailing unused chunks on Actor `hibernate()`.
    #[inline]
    pub fn shrink_unused_chunks(&mut self) {
        if self.len_cached == 0 {
            self.chunks.clear();
            self.chunks.shrink_to_fit();
            return;
        }
        let (last_c, _) = Self::locate(self.len_cached - 1);
        self.chunks.truncate(last_c + 1);
        self.chunks.shrink_to_fit();
    }

    #[inline]
    fn push_cow(&mut self, item: CowText) -> u64 {
        let idx = self.len_cached;
        let (c, off) = Self::locate(idx);
        if c == 0 && !self.chunks.is_empty() && off >= self.chunks[0].len() {
            let old_c0 = std::mem::replace(&mut self.chunks[0], Box::new([]));
            let mut full: Vec<CowText> = Vec::with_capacity(FIRST_CHUNK_LEN);
            full.extend(old_c0.into_vec());
            full.resize_with(FIRST_CHUNK_LEN, || CowText::Empty);
            self.chunks[0] = full.into_boxed_slice();
        }
        while self.chunks.len() <= c {
            let next_c = self.chunks.len();
            let cap = FIRST_CHUNK_LEN << next_c;
            let chunk: Box<[CowText]> = (0..cap).map(|_| CowText::Empty).collect();
            self.chunks.push(chunk);
        }
        self.chunks[c][off] = item;
        self.len_cached = idx + 1;
        idx as u64
    }

    #[inline]
    pub fn push(&mut self, s: String) {
        let _ = self.push_cow(CowText::Owned(s));
    }

    #[inline]
    pub fn push_owned_string(&mut self, s: String) -> u64 {
        if s.len() <= INLINE_TEXT_CAP {
            self.push_cow(CowText::from_inline_str(&s))
        } else {
            self.push_cow(CowText::Owned(s))
        }
    }

    /// Push a `&str` using 23-byte `CowText::Inline` SSO when `s.len() <= 23` (0 heap allocs!).
    #[inline]
    pub fn push_str_slice(&mut self, s: &str) -> u64 {
        if s.len() <= INLINE_TEXT_CAP {
            self.push_cow(CowText::from_inline_str(s))
        } else {
            self.push_cow(CowText::Owned(s.to_owned()))
        }
    }

    #[inline]
    pub(super) fn push_cow_handle(&mut self, item: CowText) -> u64 {
        self.push_cow(item)
    }

    #[inline]
    pub(super) fn push_shared(&mut self, arc: Arc<String>) {
        let _ = self.push_shared_handle(arc);
    }

    #[inline]
    pub(super) fn push_shared_handle(&mut self, arc: Arc<String>) -> u64 {
        let len = arc.len() as u32;
        self.push_cow(CowText::Shared {
            arc,
            start: 0,
            end: len,
        })
    }

    #[inline]
    pub(super) fn push_shared_slice(&mut self, arc: Arc<String>, start: u32, end: u32) -> u64 {
        self.push_cow(CowText::Shared { arc, start, end })
    }

    #[inline]
    fn slot_ref(&self, idx: usize) -> Option<&CowText> {
        if idx >= self.len_cached {
            return None;
        }
        let (c, off) = Self::locate(idx);
        Some(&self.chunks[c][off])
    }

    #[inline]
    fn slot_mut(&mut self, idx: usize) -> Option<&mut CowText> {
        if idx >= self.len_cached {
            return None;
        }
        let (c, off) = Self::locate(idx);
        Some(&mut self.chunks[c][off])
    }

    /// Promote slot `idx` into a shareable `(Arc<String>, base_start, base_end)` for zero-copy slicing.
    #[inline]
    pub(super) fn share_backing(&mut self, idx: usize) -> Option<(Arc<String>, u32, u32)> {
        let slot = self.slot_mut(idx)?;
        match slot {
            CowText::Shared { arc, start, end } => Some((Arc::clone(arc), *start, *end)),
            CowText::Owned(s) => {
                if s.len() > u32::MAX as usize {
                    return None;
                }
                let owned = std::mem::take(s);
                let len = owned.len() as u32;
                let arc = Arc::new(owned);
                let cloned = Arc::clone(&arc);
                *slot = CowText::Shared {
                    arc,
                    start: 0,
                    end: len,
                };
                Some((cloned, 0, len))
            }
            CowText::Inline { .. } | CowText::Empty => None,
        }
    }

    #[inline]
    pub(super) fn share_slot(&mut self, idx: usize) -> Option<Arc<String>> {
        let slot = self.slot_mut(idx)?;
        Some(match slot {
            CowText::Shared { arc, start, end } => {
                if *start == 0 && (*end as usize) == arc.len() {
                    Arc::clone(arc)
                } else {
                    Arc::new(arc.as_str()[(*start as usize)..(*end as usize)].to_owned())
                }
            }
            CowText::Owned(s) => {
                let owned = std::mem::take(s);
                let len = owned.len() as u32;
                let arc = Arc::new(owned);
                let cloned = Arc::clone(&arc);
                *slot = CowText::Shared {
                    arc,
                    start: 0,
                    end: len,
                };
                cloned
            }
            CowText::Inline { len, buf } => {
                let s = unsafe { std::str::from_utf8_unchecked(&buf[..usize::from(*len)]) };
                Arc::new(s.to_owned())
            }
            CowText::Empty => Arc::new(String::new()),
        })
    }

    #[inline]
    pub fn get(&self, idx: usize) -> Option<&str> {
        self.slot_ref(idx).map(CowText::as_str)
    }

    #[inline]
    pub fn get_len_and_cap(&self, idx: usize) -> Option<(usize, usize)> {
        self.slot_ref(idx).map(CowText::len_and_cap)
    }

    #[inline]
    pub fn get_mut_unique(&mut self, idx: usize) -> Option<&mut String> {
        self.slot_mut(idx).and_then(CowText::get_mut_unique)
    }

    #[inline]
    pub fn make_mut_checked(
        &mut self,
        idx: usize,
        extra_cap: usize,
        max_extra_budget: usize,
    ) -> Result<(&mut String, usize), u32> {
        let Some(slot) = self.slot_mut(idx) else {
            return Err(FAULT_INVALID_VALUE);
        };
        slot.make_mut_checked(extra_cap, max_extra_budget)
    }

    #[inline]
    pub fn make_mut_and_str_checked(
        &mut self,
        dst_idx: usize,
        src_idx: usize,
        max_extra_budget: usize,
    ) -> Result<(&mut String, &str, usize), u32> {
        if dst_idx == src_idx || dst_idx >= self.len_cached || src_idx >= self.len_cached {
            return Err(FAULT_INVALID_VALUE);
        }
        let (dc, doff) = Self::locate(dst_idx);
        let (sc, soff) = Self::locate(src_idx);
        if dc == sc {
            let Ok([dst_slot, src_slot]) = self.chunks[dc].get_disjoint_mut([doff, soff]) else {
                return Err(FAULT_INVALID_VALUE);
            };
            let suffix_len = src_slot.as_str().len();
            let (dst, cow_extra) = dst_slot.make_mut_checked(suffix_len, max_extra_budget)?;
            Ok((dst, src_slot.as_str(), cow_extra))
        } else {
            let Ok([d_chunk, s_chunk]) = self.chunks.get_disjoint_mut([dc, sc]) else {
                return Err(FAULT_INVALID_VALUE);
            };
            let dst_slot = &mut d_chunk[doff];
            let src_slot = &s_chunk[soff];
            let suffix_len = src_slot.as_str().len();
            let (dst, cow_extra) = dst_slot.make_mut_checked(suffix_len, max_extra_budget)?;
            Ok((dst, src_slot.as_str(), cow_extra))
        }
    }

    /// O(1) lazy shared or inline clone of an existing slot.
    #[inline]
    pub fn clone_slot(&mut self, idx: usize) -> Option<u64> {
        let slot = self.slot_mut(idx)?;
        let cloned = match slot {
            CowText::Empty => CowText::Empty,
            CowText::Inline { len, buf } => CowText::Inline {
                len: *len,
                buf: *buf,
            },
            CowText::Shared { arc, start, end } => CowText::Shared {
                arc: Arc::clone(arc),
                start: *start,
                end: *end,
            },
            CowText::Owned(s) => {
                let owned = std::mem::take(s);
                let len = owned.len() as u32;
                let arc = Arc::new(owned);
                let c = Arc::clone(&arc);
                *slot = CowText::Shared {
                    arc,
                    start: 0,
                    end: len,
                };
                CowText::Shared {
                    arc: c,
                    start: 0,
                    end: len,
                }
            }
        };
        Some(self.push_cow(cloned))
    }

    /// Truncate back to `new_len`, returning the total heap capacity of uniquely
    /// owned string buffers freed by this rewind.
    #[inline]
    pub fn truncate_reclaiming_bytes(&mut self, new_len: usize) -> usize {
        if new_len >= self.len_cached {
            return 0;
        }
        let mut freed = 0usize;
        for idx in new_len..self.len_cached {
            let (c, off) = Self::locate(idx);
            let old = std::mem::replace(&mut self.chunks[c][off], CowText::Empty);
            freed = freed.saturating_add(old.unique_capacity());
        }
        self.len_cached = new_len;
        freed
    }

    /// Compact slots according to `remap[old_idx] -> new_idx` (`u32::MAX` = dead),
    /// releasing trailing unused chunks when `shrink` is requested and returning surviving string bytes.
    pub(super) fn compact_keep(&mut self, remap: &[u32], new_len: usize, shrink: bool) -> usize {
        debug_assert_eq!(remap.len(), self.len_cached);
        if new_len == 0 {
            let old_len = self.len_cached;
            for idx in 0..old_len {
                let (c, off) = Self::locate(idx);
                self.chunks[c][off] = CowText::Empty;
            }
            self.len_cached = 0;
            if shrink || self.chunks.len() > 2 {
                self.chunks.clear();
                if shrink {
                    self.chunks.shrink_to_fit();
                }
            }
            return 0;
        }
        if !shrink
            && new_len == self.len_cached
            && remap.iter().enumerate().all(|(i, &d)| d as usize == i)
        {
            let mut bytes = 0usize;
            for idx in 0..new_len {
                let (c, off) = Self::locate(idx);
                bytes = bytes.saturating_add(self.chunks[c][off].retained_capacity());
            }
            return bytes;
        }

        let mut next: Vec<CowText> = (0..new_len).map(|_| CowText::Empty).collect();
        let old_len = self.len_cached;
        for (old_idx, &dst) in remap.iter().enumerate().take(old_len) {
            let (c, off) = Self::locate(old_idx);
            let slot = std::mem::replace(&mut self.chunks[c][off], CowText::Empty);
            if dst != u32::MAX {
                next[dst as usize] = slot;
            }
        }
        self.len_cached = 0;
        if shrink {
            self.chunks.clear();
            if new_len <= FIRST_CHUNK_LEN {
                let mut bytes = 0usize;
                for slot in &mut next {
                    if let Some(s) = slot.get_mut_unique() {
                        s.shrink_to_fit();
                    }
                    bytes = bytes.saturating_add(slot.retained_capacity());
                }
                self.chunks = Vec::with_capacity(1);
                self.chunks.push(next.into_boxed_slice());
                self.len_cached = new_len;
                return bytes;
            }
        }
        let mut bytes = 0usize;
        for mut slot in next {
            if shrink {
                if let Some(s) = slot.get_mut_unique() {
                    s.shrink_to_fit();
                }
            }
            bytes = bytes.saturating_add(slot.retained_capacity());
            let _ = self.push_cow(slot);
        }
        if shrink {
            self.shrink_unused_chunks();
            self.chunks.shrink_to_fit();
        } else if self.chunks.len() > Self::locate(new_len - 1).0 + 2 {
            self.chunks.truncate(Self::locate(new_len - 1).0 + 2);
        }
        bytes
    }
}

impl std::fmt::Debug for CowText {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Debug::fmt(self.as_str(), f)
    }
}

impl std::ops::Deref for CowText {
    type Target = str;

    #[inline]
    fn deref(&self) -> &str {
        self.as_str()
    }
}

impl PartialEq<str> for CowText {
    #[inline]
    fn eq(&self, other: &str) -> bool {
        self.as_str() == other
    }
}

impl PartialEq<&str> for CowText {
    #[inline]
    fn eq(&self, other: &&str) -> bool {
        self.as_str() == *other
    }
}

impl PartialEq<String> for CowText {
    #[inline]
    fn eq(&self, other: &String) -> bool {
        self.as_str() == other.as_str()
    }
}

impl std::ops::Index<usize> for TextArena {
    type Output = CowText;

    #[inline]
    fn index(&self, idx: usize) -> &Self::Output {
        self.slot_ref(idx).expect("TextArena index out of bounds")
    }
}

use celc_mir::sum_layout::{max_heap_bytes, MAX_TEXT_BYTES};

use super::{JitContext, FAULT_BOUNDS, FAULT_INVALID_VALUE, FAULT_MEMORY};

pub(super) const CONST_TEXT_TAG: u64 = 1u64 << 63;
pub(super) const BORROWED_TEXT_TAG: u64 = 1u64 << 62;
const IMMUTABLE_TEXT_TAGS: u64 = CONST_TEXT_TAG | BORROWED_TEXT_TAG;

#[inline]
pub(super) fn resolve_borrowed<'a>(ctx: &'a JitContext<'_>, handle: u64) -> Option<&'a str> {
    let idx = (handle & !BORROWED_TEXT_TAG) as usize;
    let bt = *ctx.borrowed_texts.get(..ctx.borrowed_texts_len)?.get(idx)?;
    let (ptr, len) = (bt.ptr, bt.len);
    if len == 0 {
        return Some("");
    }
    let slice = unsafe { std::slice::from_raw_parts(ptr, len) };
    Some(unsafe { std::str::from_utf8_unchecked(slice) })
}

pub(super) fn resolve_str<'a>(ctx: &'a JitContext, handle: u64) -> Option<&'a str> {
    if handle == ctx.text_fast_handle {
        let len = ctx.text_fast_len as usize;
        if len == 0 {
            return Some("");
        }
        if ctx.text_fast_ptr.is_null() {
            return None;
        }
        let slice = unsafe { std::slice::from_raw_parts(ctx.text_fast_ptr, len) };
        return Some(unsafe { std::str::from_utf8_unchecked(slice) });
    }
    if (handle & BORROWED_TEXT_TAG) != 0 {
        return resolve_borrowed(ctx, handle);
    }
    if (handle & CONST_TEXT_TAG) != 0 {
        let idx = (handle & !CONST_TEXT_TAG) as usize;
        if ctx.const_texts.is_null() {
            return None;
        }
        let pool = unsafe { &*ctx.const_texts };
        return pool.get(idx).map(String::as_str);
    }
    ctx.texts.get(handle as usize)
}

pub(super) fn resolve_len_and_cap(ctx: &JitContext<'_>, handle: u64) -> Option<(usize, usize)> {
    if handle == ctx.text_fast_handle {
        return Some((ctx.text_fast_len as usize, ctx.text_fast_cap as usize));
    }
    if (handle & BORROWED_TEXT_TAG) != 0 {
        let idx = (handle & !BORROWED_TEXT_TAG) as usize;
        let len = ctx.borrowed_texts.get(..ctx.borrowed_texts_len)?.get(idx)?.len;
        return Some((len, len));
    }
    if (handle & CONST_TEXT_TAG) != 0 {
        let idx = (handle & !CONST_TEXT_TAG) as usize;
        if ctx.const_texts.is_null() {
            return None;
        }
        let pool = unsafe { &*ctx.const_texts };
        return pool.get(idx).map(|s| (s.len(), s.capacity()));
    }
    ctx.texts.get_len_and_cap(handle as usize)
}

pub(super) fn export_shared_arc(ctx: &mut JitContext<'_>, handle: u64) -> Option<Arc<String>> {
    if handle == ctx.text_fast_handle {
        ctx.sync_text_fast();
        ctx.text_fast_handle = u64::MAX;
        ctx.text_fast_ptr = std::ptr::null_mut();
        ctx.text_fast_len = 0;
        ctx.text_fast_cap = 0;
    }
    if (handle & CONST_TEXT_TAG) != 0 {
        let idx = (handle & !CONST_TEXT_TAG) as usize;
        if !ctx.const_text_arcs.is_null() {
            let arcs = unsafe { &*ctx.const_text_arcs };
            if let Some(arc) = arcs.get(idx) {
                return Some(Arc::clone(arc));
            }
        }
        return resolve_str(ctx, handle).map(|s| Arc::new(s.to_owned()));
    }
    if (handle & BORROWED_TEXT_TAG) != 0 {
        return resolve_borrowed(ctx, handle).map(|s| Arc::new(s.to_owned()));
    }
    ctx.texts.share_slot(handle as usize)
}

/// Zero-copy substring handle creator:
/// - `<= 23` bytes -> `CowText::Inline` (0 heap allocations)
/// - `> 23` bytes from `CONST_TEXT_TAG` (with `const_text_arcs`) or `TextArena` `Owned`/`Shared`
///   -> `CowText::Shared { arc, start, end }` ($O(1)$ `Arc::clone`, 0 byte copies!).
pub(super) fn push_host_str_checked(ctx: &mut JitContext<'_>, s: &str) -> u64 {
    ctx.sync_text_fast();
    if s.len() <= INLINE_TEXT_CAP {
        let inline = CowText::from_inline_str(s);
        if !check_mem(ctx, std::mem::size_of::<CowText>()) {
            return 0;
        }
        return ctx.texts.push_cow(inline);
    }
    if !precheck_mem(ctx, s.len()) {
        return 0;
    }
    let Some(mut out) = try_alloc_string(ctx, s.len()) else {
        return 0;
    };
    out.push_str(s);
    if !check_mem(ctx, out.capacity()) {
        return 0;
    }
    let id = ctx.texts.len() as u64;
    ctx.texts.push(out);
    id
}

pub(super) fn slice_handle_checked(
    ctx: &mut JitContext<'_>,
    handle: u64,
    start: usize,
    end: usize,
) -> Option<u64> {
    if handle == ctx.text_fast_handle {
        ctx.sync_text_fast();
    }
    let slice_len = {
        let s = resolve_str(ctx, handle)?;
        let sub = s.get(start..end)?;
        if sub.len() <= INLINE_TEXT_CAP {
            let inline = CowText::from_inline_str(sub);
            if !check_mem(ctx, std::mem::size_of::<CowText>()) {
                return None;
            }
            return Some(ctx.texts.push_cow(inline));
        }
        sub.len()
    };

    if end <= u32::MAX as usize {
        if (handle & CONST_TEXT_TAG) != 0 && !ctx.const_text_arcs.is_null() {
            let idx = (handle & !CONST_TEXT_TAG) as usize;
            let arcs = unsafe { &*ctx.const_text_arcs };
            if let Some(arc) = arcs.get(idx) {
                if !check_mem(ctx, std::mem::size_of::<CowText>()) {
                    return None;
                }
                return Some(ctx.texts.push_shared_slice(
                    Arc::clone(arc),
                    start as u32,
                    end as u32,
                ));
            }
        } else if (handle & IMMUTABLE_TEXT_TAGS) == 0 {
            if let Some((arc, base_start, _base_end)) = ctx.texts.share_backing(handle as usize) {
                let abs_start = (base_start as usize).checked_add(start)?;
                let abs_end = (base_start as usize).checked_add(end)?;
                if abs_end <= u32::MAX as usize {
                    if !check_mem(ctx, std::mem::size_of::<CowText>()) {
                        return None;
                    }
                    return Some(ctx.texts.push_shared_slice(
                        arc,
                        abs_start as u32,
                        abs_end as u32,
                    ));
                }
            }
        }
    }

    if !precheck_mem(ctx, slice_len) {
        return None;
    }
    let mut out = try_alloc_string(ctx, slice_len)?;
    let src_slice = resolve_str(ctx, handle)?.get(start..end)?;
    out.push_str(src_slice);
    if !check_mem(ctx, out.capacity()) {
        return None;
    }
    let id = ctx.texts.len() as u64;
    ctx.texts.push(out);
    Some(id)
}

#[inline]
fn try_alloc_string(ctx: &mut JitContext, cap: usize) -> Option<String> {
    let mut out = String::new();
    if cap > 0 && out.try_reserve(cap).is_err() {
        ctx.fault = FAULT_MEMORY;
        return None;
    }
    Some(out)
}

#[inline]
fn available_mem_budget(ctx: &mut JitContext) -> usize {
    if ctx.max_memory_bytes == usize::MAX {
        return usize::MAX;
    }
    ctx.sync_pure_heap_bytes();
    ctx.max_memory_bytes.saturating_sub(ctx.heap_bytes)
}

fn precheck_mem(ctx: &mut JitContext, needed_bytes: usize) -> bool {
    if needed_bytes == 0 || ctx.max_memory_bytes == usize::MAX {
        return true;
    }
    ctx.sync_pure_heap_bytes();
    if ctx.heap_bytes.saturating_add(needed_bytes) > ctx.max_memory_bytes {
        ctx.fault = FAULT_MEMORY;
        return false;
    }
    true
}

fn check_mem(ctx: &mut JitContext, extra_bytes: usize) -> bool {
    if ctx.max_memory_bytes == usize::MAX {
        ctx.heap_bytes = ctx.heap_bytes.saturating_add(extra_bytes);
        return true;
    }
    ctx.sync_pure_heap_bytes();
    let next = ctx.heap_bytes.saturating_add(extra_bytes);
    if next > ctx.max_memory_bytes {
        ctx.fault = FAULT_MEMORY;
        return false;
    }
    ctx.heap_bytes = next;
    true
}

fn parse_index(ctx: &mut JitContext, raw: u64, is_signed: u8) -> Option<usize> {
    if is_signed != 0 {
        usize::try_from(raw as i64).ok().or_else(|| {
            ctx.fault = FAULT_BOUNDS;
            None
        })
    } else {
        usize::try_from(raw).ok().or_else(|| {
            ctx.fault = FAULT_BOUNDS;
            None
        })
    }
}

pub(super) extern "C" fn jit_text_clone(ctx: *mut JitContext, handle: u64) -> u64 {
    let ctx = unsafe { &mut *ctx };
    if (handle & IMMUTABLE_TEXT_TAGS) != 0 {
        return handle;
    }
    if handle == ctx.text_fast_handle {
        ctx.sync_text_fast();
    }
    if ctx.texts.get(handle as usize).is_none() {
        ctx.fault = FAULT_INVALID_VALUE;
        return 0;
    }
    if !check_mem(ctx, std::mem::size_of::<CowText>()) {
        return 0;
    }
    let Some(id) = ctx.texts.clone_slot(handle as usize) else {
        ctx.fault = FAULT_INVALID_VALUE;
        return 0;
    };
    if let Some(ord) = ctx.get_cached_text_map_ord(handle as usize) {
        ctx.set_cached_text_map_ord(id as usize, ord);
    } else if id <= u32::MAX as u64 && handle <= u32::MAX as u64 {
        ctx.last_text_clone = (id as u32, handle as u32);
    }
    id
}

pub(super) extern "C" fn jit_text_len(ctx: *mut JitContext, handle: u64) -> u64 {
    let ctx = unsafe { &mut *ctx };
    match resolve_str(ctx, handle) {
        Some(s) => s.len() as u64,
        None => {
            ctx.fault = FAULT_INVALID_VALUE;
            0
        }
    }
}

pub(super) extern "C" fn jit_text_eq(ctx: *mut JitContext, left: u64, right: u64) -> u8 {
    let ctx = unsafe { &mut *ctx };
    if left == right {
        if resolve_str(ctx, left).is_some() {
            return 1;
        }
        ctx.fault = FAULT_INVALID_VALUE;
        return 0;
    }
    if (left & right & CONST_TEXT_TAG) != 0 {
        return 0;
    }
    match (resolve_str(ctx, left), resolve_str(ctx, right)) {
        (Some(a), Some(b)) => {
            u8::from(a.len() == b.len() && (std::ptr::eq(a.as_ptr(), b.as_ptr()) || a.as_bytes() == b.as_bytes()))
        }
        _ => {
            ctx.fault = FAULT_INVALID_VALUE;
            0
        }
    }
}

pub(super) extern "C" fn jit_text_concat(
    ctx: *mut JitContext,
    left: u64,
    right: u64,
    is_inline_text: u8,
    moved: u8,
) -> u64 {
    let ctx = unsafe { &mut *ctx };
    ctx.sync_text_fast();
    let limit = if is_inline_text != 0 {
        MAX_TEXT_BYTES
    } else {
        max_heap_bytes()
    };
    if moved != 0 && left & IMMUTABLE_TEXT_TAGS == 0 && left != right {
        let idx = left as usize;
        let (Some(dst_len), Some(suffix_len)) = (
            ctx.texts.get(idx).map(str::len),
            resolve_str(ctx, right).map(str::len),
        ) else {
            ctx.fault = FAULT_INVALID_VALUE;
            return 0;
        };
        if suffix_len > limit.saturating_sub(dst_len) || dst_len > limit {
            ctx.fault = FAULT_INVALID_VALUE;
            return 0;
        }
        let avail_budget = available_mem_budget(ctx);
        let pair: Result<(&mut String, &str, usize), u32> = if right & CONST_TEXT_TAG != 0 {
            let pool = unsafe { ctx.const_texts.as_ref() };
            match pool
                .and_then(|p| p.get((right & !CONST_TEXT_TAG) as usize))
                .map(String::as_str)
            {
                Some(suffix) => ctx
                    .texts
                    .make_mut_checked(idx, suffix.len(), avail_budget)
                    .map(|(dst, cow_extra)| (dst, suffix, cow_extra)),
                None => Err(FAULT_INVALID_VALUE),
            }
        } else if right & BORROWED_TEXT_TAG != 0 {
            let bidx = (right & !BORROWED_TEXT_TAG) as usize;
            let borrowed = ctx
                .borrowed_texts
                .get(..ctx.borrowed_texts_len)
                .and_then(|s| s.get(bidx))
                .copied()
                .map(|bt| {
                    if bt.len == 0 {
                        ""
                    } else {
                        unsafe {
                            std::str::from_utf8_unchecked(std::slice::from_raw_parts(bt.ptr, bt.len))
                        }
                    }
                });
            match borrowed {
                Some(suffix) => ctx
                    .texts
                    .make_mut_checked(idx, suffix.len(), avail_budget)
                    .map(|(dst, cow_extra)| (dst, suffix, cow_extra)),
                None => Err(FAULT_INVALID_VALUE),
            }
        } else {
            ctx.texts
                .make_mut_and_str_checked(idx, right as usize, avail_budget)
        };
        let (dst, suffix, cow_extra) = match pair {
            Ok(v) => v,
            Err(fault) => {
                ctx.fault = fault;
                return 0;
            }
        };
        let old_cap = dst.capacity();
        let needed_grow = (dst.len() + suffix.len()).saturating_sub(old_cap);
        if needed_grow > 0 && ctx.max_memory_bytes != usize::MAX {
            let projected = ctx
                .heap_bytes
                .saturating_add(cow_extra)
                .saturating_add(needed_grow);
            if projected > ctx.max_memory_bytes {
                ctx.fault = FAULT_MEMORY;
                return 0;
            }
        }
        if dst.try_reserve(suffix.len()).is_err() {
            ctx.fault = FAULT_MEMORY;
            return 0;
        }
        dst.push_str(suffix);
        let extra = cow_extra.saturating_add(dst.capacity() - old_cap);
        ctx.invalidate_text_map_ord(idx);
        if extra != 0 && !check_mem(ctx, extra) {
            return 0;
        }
        return left;
    }
    let (Some(l_len), Some(r_len)) = (
        resolve_str(ctx, left).map(str::len),
        resolve_str(ctx, right).map(str::len),
    ) else {
        ctx.fault = FAULT_INVALID_VALUE;
        return 0;
    };
    let Some(total) = l_len.checked_add(r_len).filter(|&n| n <= limit) else {
        ctx.fault = FAULT_INVALID_VALUE;
        return 0;
    };
    if total <= INLINE_TEXT_CAP {
        let mut buf = [0u8; INLINE_TEXT_CAP];
        if let Some(l) = resolve_str(ctx, left) {
            buf[..l.len()].copy_from_slice(l.as_bytes());
        }
        if let Some(r) = resolve_str(ctx, right) {
            buf[l_len..l_len + r.len()].copy_from_slice(r.as_bytes());
        }
        if !check_mem(ctx, std::mem::size_of::<CowText>()) {
            return 0;
        }
        return ctx.texts.push_cow(CowText::Inline {
            len: total as u8,
            buf,
        });
    }
    if !precheck_mem(ctx, total) {
        return 0;
    }
    let avail = available_mem_budget(ctx);
    let alloc_cap = total
        .max(l_len.saturating_mul(2))
        .min(limit)
        .min(avail)
        .max(total);
    let Some(mut out) = try_alloc_string(ctx, alloc_cap) else {
        return 0;
    };
    if let Some(l) = resolve_str(ctx, left) {
        out.push_str(l);
    }
    if let Some(r) = resolve_str(ctx, right) {
        out.push_str(r);
    }
    if !check_mem(ctx, out.capacity()) {
        return 0;
    }
    let id = ctx.texts.len() as u64;
    ctx.texts.push(out);
    id
}

pub(super) unsafe extern "C" fn jit_text_append_word(
    raw: *mut JitContext,
    left: u64,
    word: u64,
    count: u8,
) -> u64 {
    let ctx = unsafe { &mut *raw };
    ctx.sync_text_fast();
    let bytes = word.to_le_bytes();
    let Some(prefix) = bytes.get(..usize::from(count)) else {
        ctx.fault = FAULT_INVALID_VALUE;
        return 0;
    };
    let suffix = unsafe { std::str::from_utf8_unchecked(prefix) };
    if left & IMMUTABLE_TEXT_TAGS != 0 {
        let Some(src_len) = resolve_str(ctx, left).map(str::len) else {
            ctx.fault = FAULT_INVALID_VALUE;
            return 0;
        };
        let len = src_len + suffix.len();
        if len > max_heap_bytes() {
            ctx.fault = FAULT_INVALID_VALUE;
            return 0;
        }
        let init_cap = len
            .max(64)
            .min(available_mem_budget(ctx).max(len))
            .min(max_heap_bytes());
        let Some(mut text) = try_alloc_string(ctx, init_cap) else {
            return 0;
        };
        let Some(src) = resolve_str(ctx, left) else {
            ctx.fault = FAULT_INVALID_VALUE;
            return 0;
        };
        text.push_str(src);
        text.push_str(suffix);
        if !check_mem(ctx, text.capacity()) {
            return 0;
        }
        let handle = ctx.texts.len() as u64;
        ctx.texts.push(text);
        if let Some(dst) = ctx.texts.get_mut_unique(handle as usize) {
            ctx.text_fast_handle = handle;
            ctx.text_fast_ptr = unsafe { dst.as_mut_vec().as_mut_ptr() };
            ctx.text_fast_len = dst.len() as u64;
            ctx.text_fast_cap = dst.capacity().min(max_heap_bytes()) as u64;
        }
        return handle;
    }
    let index = left as usize;
    let Some(len) = ctx.texts.get(index).map(str::len) else {
        ctx.fault = FAULT_INVALID_VALUE;
        return 0;
    };
    let new_len = len + suffix.len();
    if new_len > max_heap_bytes() {
        ctx.fault = FAULT_INVALID_VALUE;
        return 0;
    }
    let avail_budget = available_mem_budget(ctx);
    ctx.invalidate_text_map_ord(index);
    let (dst, cow_extra) = match ctx.texts.make_mut_checked(index, bytes.len(), avail_budget) {
        Ok(v) => v,
        Err(fault) => {
            ctx.fault = fault;
            return 0;
        }
    };
    let capacity = dst.capacity();
    let grow_extra = if capacity - len >= bytes.len() {
        unsafe {
            let buffer = dst.as_mut_vec();
            buffer.as_mut_ptr().add(len).cast::<[u8; 8]>().write(bytes);
            buffer.set_len(new_len);
        }
        0
    } else {
        if dst.try_reserve(suffix.len()).is_err() {
            ctx.fault = FAULT_MEMORY;
            return 0;
        }
        dst.push_str(suffix);
        dst.capacity() - capacity
    };
    let total_extra = cow_extra.saturating_add(grow_extra);
    if total_extra != 0 && !check_mem(ctx, total_extra) {
        return 0;
    }
    if let Some(dst) = ctx.texts.get_mut_unique(index) {
        ctx.text_fast_handle = left;
        ctx.text_fast_ptr = unsafe { dst.as_mut_vec().as_mut_ptr() };
        ctx.text_fast_len = dst.len() as u64;
        ctx.text_fast_cap = dst.capacity().min(max_heap_bytes()) as u64;
    } else {
        debug_assert!(false, "jit_text_append_word re-arm expected unique owned text slot");
    }
    left
}

/// Best-effort, never-faulting pre-reservation for `TextConcatLoop`.
/// Allocates/grows up to `min(extra_bytes, 64 KiB)` once on loop entry when no
/// explicit memory limit is active, so small/medium loops run 100% in the
/// register-hoisted fast path without incremental realloc churn. Under an explicit
/// `max_memory_bytes` cap or shared CoW handles, returns `left` unchanged so
/// `tc_slow` preserves exact MIR OOM/CoW semantics without ever touching `ctx.fault`.
pub(super) unsafe extern "C" fn jit_text_reserve_loop(
    raw: *mut JitContext,
    left: u64,
    extra_bytes: u64,
) -> u64 {
    let ctx = unsafe { &mut *raw };
    ctx.sync_text_fast();
    if ctx.max_memory_bytes != usize::MAX {
        return left;
    }
    let extra = usize::try_from(extra_bytes).unwrap_or(65_536).min(65_536);
    if extra == 0 {
        return left;
    }
    let max_heap = max_heap_bytes();
    if left & IMMUTABLE_TEXT_TAGS != 0 {
        let Some(src_len) = resolve_str(ctx, left).map(str::len) else {
            return left;
        };
        let want_cap = src_len.saturating_add(extra);
        if want_cap > max_heap {
            return left;
        }
        let mut text = String::new();
        if text.try_reserve_exact(want_cap).is_err() || text.capacity() > max_heap {
            return left;
        }
        let Some(src) = resolve_str(ctx, left) else {
            return left;
        };
        text.push_str(src);
        ctx.heap_bytes = ctx.heap_bytes.saturating_add(text.capacity());
        let handle = ctx.texts.len() as u64;
        ctx.texts.push(text);
        if let Some(dst) = ctx.texts.get_mut_unique(handle as usize) {
            ctx.text_fast_handle = handle;
            ctx.text_fast_ptr = unsafe { dst.as_mut_vec().as_mut_ptr() };
            ctx.text_fast_len = dst.len() as u64;
            ctx.text_fast_cap = dst.capacity().min(max_heap) as u64;
        }
        return handle;
    }
    let index = left as usize;
    let Some(dst) = ctx.texts.get_mut_unique(index) else {
        return left;
    };
    let cur_len = dst.len();
    let cur_cap = dst.capacity();
    let want_cap = cur_len.saturating_add(extra);
    if want_cap > cur_cap {
        if want_cap > max_heap || dst.try_reserve_exact(want_cap - cur_len).is_err() {
            return left;
        }
        let grow_extra = dst.capacity().saturating_sub(cur_cap);
        ctx.heap_bytes = ctx.heap_bytes.saturating_add(grow_extra);
    }
    if let Some(dst) = ctx.texts.get_mut_unique(index) {
        ctx.text_fast_handle = left;
        ctx.text_fast_ptr = unsafe { dst.as_mut_vec().as_mut_ptr() };
        ctx.text_fast_len = dst.len() as u64;
        ctx.text_fast_cap = dst.capacity().min(max_heap) as u64;
    }
    left
}

pub(super) extern "C" fn jit_text_slice(
    ctx: *mut JitContext,
    handle: u64,
    start_raw: u64,
    start_signed: u8,
    end_raw: u64,
    end_signed: u8,
) -> u64 {
    let ctx = unsafe { &mut *ctx };
    let (Some(start), Some(end)) = (
        parse_index(ctx, start_raw, start_signed),
        parse_index(ctx, end_raw, end_signed),
    ) else {
        return 0;
    };
    let valid = resolve_str(ctx, handle).is_some_and(|s| s.get(start..end).is_some());
    if !valid {
        ctx.fault = FAULT_INVALID_VALUE;
        return 0;
    }
    slice_handle_checked(ctx, handle, start, end).unwrap_or(0)
}

pub(super) extern "C" fn jit_text_splice(
    ctx: *mut JitContext,
    handle: u64,
    start_raw: u64,
    start_signed: u8,
    end_raw: u64,
    end_signed: u8,
    replacement: u64,
) -> u64 {
    let ctx = unsafe { &mut *ctx };
    let (Some(start), Some(end)) = (
        parse_index(ctx, start_raw, start_signed),
        parse_index(ctx, end_raw, end_signed),
    ) else {
        return 0;
    };
    let (Some(src), Some(rep)) = (resolve_str(ctx, handle), resolve_str(ctx, replacement)) else {
        ctx.fault = FAULT_INVALID_VALUE;
        return 0;
    };
    if src.get(start..end).is_none() {
        ctx.fault = FAULT_INVALID_VALUE;
        return 0;
    }
    let Some(length) = src
        .len()
        .checked_sub(end - start)
        .and_then(|n| n.checked_add(rep.len()))
        .filter(|&n| n <= max_heap_bytes())
    else {
        ctx.fault = FAULT_INVALID_VALUE;
        return 0;
    };
    if !precheck_mem(ctx, length) {
        return 0;
    }
    let Some(mut out) = try_alloc_string(ctx, length) else {
        return 0;
    };
    let (Some(src), Some(rep)) = (resolve_str(ctx, handle), resolve_str(ctx, replacement)) else {
        ctx.fault = FAULT_INVALID_VALUE;
        return 0;
    };
    let (Some(head), Some(tail)) = (src.get(..start), src.get(end..)) else {
        ctx.fault = FAULT_INVALID_VALUE;
        return 0;
    };
    out.push_str(head);
    out.push_str(rep);
    out.push_str(tail);
    if !check_mem(ctx, out.capacity()) {
        return 0;
    }
    let id = ctx.texts.len() as u64;
    ctx.texts.push(out);
    id
}

pub(super) extern "C" fn jit_text_truncate(
    ctx: *mut JitContext,
    handle: u64,
    len_raw: u64,
    is_signed: u8,
) -> u64 {
    let ctx = unsafe { &mut *ctx };
    let Some(req_len) = parse_index(ctx, len_raw, is_signed) else {
        return 0;
    };
    let Some(actual) = resolve_str(ctx, handle).and_then(|s| {
        let a = req_len.min(s.len());
        s.get(..a).map(|_| a)
    }) else {
        ctx.fault = FAULT_INVALID_VALUE;
        return 0;
    };
    slice_handle_checked(ctx, handle, 0, actual).unwrap_or(0)
}

pub(super) fn rewind_texts(ctx: &mut JitContext, saved_text_len: usize) {
    if saved_text_len >= ctx.texts.len() {
        return;
    }
    if ctx.text_fast_handle != u64::MAX && (ctx.text_fast_handle as usize) >= saved_text_len {
        ctx.text_fast_handle = u64::MAX;
        ctx.text_fast_ptr = std::ptr::null_mut();
        ctx.text_fast_len = 0;
        ctx.text_fast_cap = 0;
    } else {
        ctx.sync_text_fast();
    }
    ctx.peak_heap_bytes = ctx.peak_heap_bytes.max(ctx.heap_bytes);
    let freed = ctx.texts.truncate_reclaiming_bytes(saved_text_len);
    ctx.heap_bytes = ctx.heap_bytes.saturating_sub(freed);
    if (ctx.last_text_clone.0 != u32::MAX && (ctx.last_text_clone.0 as usize) >= saved_text_len)
        || (ctx.last_text_clone.1 != u32::MAX && (ctx.last_text_clone.1 as usize) >= saved_text_len)
    {
        ctx.last_text_clone = (u32::MAX, u32::MAX);
    }
    if saved_text_len < ctx.text_map_ords.len() {
        ctx.text_map_ords.truncate(saved_text_len);
    }
    for slot in &mut ctx.string_key_cache {
        if let Some((h, _)) = *slot {
            if (h & IMMUTABLE_TEXT_TAGS) == 0 && (h as usize) >= saved_text_len {
                *slot = None;
            }
        }
    }
    ctx.invalidate_lazy_host_vm_cells(ctx.host_cells_len);
}

pub(super) extern "C" fn jit_text_mark(ctx: *mut JitContext) -> u64 {
    let ctx = unsafe { &mut *ctx };
    ctx.materialize_all_host_maps();
    ctx.texts.len() as u64
}

pub(super) extern "C" fn jit_text_rewind(ctx: *mut JitContext, saved_text_len: u64) {
    let ctx = unsafe { &mut *ctx };
    rewind_texts(ctx, saved_text_len as usize);
}

pub(super) extern "C" fn jit_text_query(
    ctx: *mut JitContext,
    handle: u64,
    needle: u64,
    query: u8,
) -> u8 {
    let ctx = unsafe { &mut *ctx };
    let (Some(src), Some(pat)) = (resolve_str(ctx, handle), resolve_str(ctx, needle)) else {
        ctx.fault = FAULT_INVALID_VALUE;
        return 0;
    };
    match query {
        0 => u8::from(src.contains(pat)),
        1 => u8::from(src.starts_with(pat)),
        2 => u8::from(src.ends_with(pat)),
        3 => match src.find(pat) {
            Some(at) => {
                ctx.wide_tmp[0] = at as u64;
                1
            }
            None => {
                ctx.wide_tmp[0] = 0;
                0
            }
        },
        _ => {
            ctx.fault = FAULT_INVALID_VALUE;
            0
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_arena_lazy_cow_isolates_mutations_and_unwraps_unique() {
        let mut arena = TextArena::new();
        arena.push("hello_world_payload".to_string());
        let orig_ptr = arena[0].as_ptr();

        // First clone promotes Owned -> Shared without copying the underlying buffer.
        let cloned_id = arena.clone_slot(0).unwrap() as usize;
        assert_eq!(cloned_id, 1);
        assert_eq!(arena[0].as_ptr(), orig_ptr);
        assert_eq!(arena[1].as_ptr(), orig_ptr);

        // Mutating the clone performs single-alloc CoW and leaves slot 0 untouched.
        let (dst, cow_extra) = arena.make_mut_checked(1, 8, usize::MAX).unwrap();
        assert!(cow_extra >= dst.len() + 8);
        dst.push_str("_mutated");
        assert_eq!(arena[0], "hello_world_payload");
        assert_eq!(arena[1], "hello_world_payload_mutated");
        assert_ne!(arena[0].as_ptr(), arena[1].as_ptr());

        // Slot 0 now has strong_count == 1; mutating it unwraps in-place without CoW copy.
        let (dst0, cow_extra0) = arena.make_mut_checked(0, 0, usize::MAX).unwrap();
        assert_eq!(cow_extra0, 0);
        assert_eq!(dst0.as_ptr(), orig_ptr);
        dst0.push('!');
        assert_eq!(arena[0], "hello_world_payload!");
        assert_eq!(arena[1], "hello_world_payload_mutated");
    }

    #[test]
    fn text_arena_cow_respects_memory_budget_without_modifying_original() {
        let mut arena = TextArena::new();
        arena.push("x".repeat(4096));
        let cloned_id = arena.clone_slot(0).unwrap() as usize;

        // Budget smaller than string length rejects CoW with FAULT_MEMORY cleanly.
        let err = arena.make_mut_checked(cloned_id, 16, 1024).unwrap_err();
        assert_eq!(err, FAULT_MEMORY);
        assert_eq!(arena[0].len(), 4096);
        assert_eq!(arena[cloned_id].len(), 4096);
        assert_eq!(arena[0].as_ptr(), arena[cloned_id].as_ptr());
    }

    #[test]
    fn text_arena_concat_cow_same_source_and_const_suffix() {
        let mut arena = TextArena::new();
        arena.push("abc".to_string());
        let t2 = arena.clone_slot(0).unwrap() as usize;
        assert_eq!(t2, 1);

        // Same-source moved concat: t1 = t1 + t2 while both share the same Rc.
        let (dst, suffix, cow_extra) = arena.make_mut_and_str_checked(0, t2, usize::MAX).unwrap();
        assert!(cow_extra > 0);
        let suffix_owned = suffix.to_string();
        dst.push_str(&suffix_owned);
        assert_eq!(arena[0], "abcabc");
        assert_eq!(arena[t2], "abc");

        // Clone again and append a const-like suffix via make_mut_checked.
        let t3 = arena.clone_slot(0).unwrap() as usize;
        let (dst3, cow_extra3) = arena.make_mut_checked(t3, 4, usize::MAX).unwrap();
        assert!(cow_extra3 > 0);
        dst3.push_str("_end");
        assert_eq!(arena[0], "abcabc");
        assert_eq!(arena[t3], "abcabc_end");
    }

    #[test]
    fn text_arena_four_way_fanout_mutation_preserves_siblings() {
        let mut arena = TextArena::new();
        arena.push("fanout_payload_1234567890".to_string());
        let orig_ptr = arena[0].as_ptr();
        let h1 = arena.clone_slot(0).unwrap() as usize;
        let h2 = arena.clone_slot(0).unwrap() as usize;
        let h3 = arena.clone_slot(0).unwrap() as usize;
        assert_eq!(arena[h1].as_ptr(), orig_ptr);
        assert_eq!(arena[h2].as_ptr(), orig_ptr);
        assert_eq!(arena[h3].as_ptr(), orig_ptr);

        // Mutate the 4th handle; the first 3 must remain unchanged and still share orig_ptr.
        let (dst3, cow_extra) = arena.make_mut_checked(h3, 4, usize::MAX).unwrap();
        assert!(cow_extra > 0);
        dst3.push_str("_v4!");
        assert_eq!(arena[0], "fanout_payload_1234567890");
        assert_eq!(arena[h1], "fanout_payload_1234567890");
        assert_eq!(arena[h2], "fanout_payload_1234567890");
        assert_eq!(arena[h3], "fanout_payload_1234567890_v4!");
        assert_eq!(arena[0].as_ptr(), orig_ptr);
        assert_eq!(arena[h1].as_ptr(), orig_ptr);
        assert_eq!(arena[h2].as_ptr(), orig_ptr);
        assert_ne!(arena[h3].as_ptr(), orig_ptr);
    }

    #[test]
    fn text_arena_randomized_multi_alias_make_mut_and_concat_differential() {
        let mut arena = TextArena::new();
        let mut oracle: Vec<String> = Vec::new();
        for seed in ["alpha", "beta_1234", "gamma_中文", ""] {
            arena.push(seed.to_string());
            oracle.push(seed.to_string());
        }
        let mut rng: u64 = 0x9e3779b97f4a7c15;
        for step in 0..250u64 {
            rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1);
            let op = (rng >> 60) % 4;
            let idx = ((rng >> 32) as usize) % oracle.len();
            match op {
                0 => {
                    let cloned = arena.clone_slot(idx).unwrap() as usize;
                    let exp = oracle[idx].clone();
                    oracle.push(exp);
                    assert_eq!(cloned, oracle.len() - 1);
                }
                1 => {
                    let suffix = format!("_{}", step % 17);
                    let (dst, _) = arena.make_mut_checked(idx, suffix.len(), usize::MAX).unwrap();
                    dst.push_str(&suffix);
                    oracle[idx].push_str(&suffix);
                }
                2 => {
                    let rhs = ((rng >> 16) as usize) % oracle.len();
                    if idx != rhs {
                        let (dst, suf, _) = arena.make_mut_and_str_checked(idx, rhs, usize::MAX).unwrap();
                        let suf_owned = suf.to_string();
                        dst.push_str(&suf_owned);
                        let exp_suf = oracle[rhs].clone();
                        oracle[idx].push_str(&exp_suf);
                    }
                }
                _ => {
                    let fresh = format!("s{step}");
                    arena.push(fresh.clone());
                    oracle.push(fresh);
                }
            }
            // Cap size to keep test fast while exercising heavy aliasing.
            if oracle.len() > 64 {
                break;
            }
        }
        assert_eq!(arena.len(), oracle.len());
        for (i, exp) in oracle.iter().enumerate() {
            assert_eq!(arena[i], *exp, "slot {i} diverged from oracle");
        }
    }

    #[test]
    fn text_arena_64kib_utf8_clone_detach_and_unique_reclaim() {
        let mut arena = TextArena::new();
        let unit = "你好Cel🦀!";
        let big = unit.repeat(65_536 / unit.len() + 1);
        assert!(big.len() >= 65_536);
        arena.push(big.clone());
        let orig_ptr = arena[0].as_ptr();
        let alias = arena.clone_slot(0).unwrap() as usize;
        assert_eq!(arena[alias].as_ptr(), orig_ptr);
        assert!(arena.get_mut_unique(0).is_none());

        let (dst, cow_extra) = arena.make_mut_checked(alias, 16, usize::MAX).unwrap();
        assert!(cow_extra >= big.len());
        dst.push_str("_tail");
        assert_eq!(arena[0], big);
        assert_eq!(arena[alias].len(), big.len() + 5);
        assert!(arena[alias].ends_with("_tail"));
        // Slot 0 is now unique again after alias detached.
        let (dst0, cow0) = arena.make_mut_checked(0, 0, usize::MAX).unwrap();
        assert_eq!(cow0, 0);
        assert_eq!(dst0.as_ptr(), orig_ptr);
    }

}
