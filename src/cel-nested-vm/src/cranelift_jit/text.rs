//! Managed `String` (`Text` / `HeapText`) arena runtime helpers for Tier 1 Cranelift JIT.
//!
//! String handles are `u64`:
//! - Bit 63 set (`CONST_TEXT_TAG`): immutable index into `CompiledProgram::const_texts` (zero-copy).
//! - Bit 63 clear: mutable index into `JitContext::texts` (dropped with `JitContext`).

use std::sync::Arc;

enum TextSlot {
    Owned(String),
    Shared(Arc<String>),
}

impl TextSlot {
    #[inline]
    fn as_string(&self) -> &String {
        match self {
            TextSlot::Owned(s) => s,
            TextSlot::Shared(arc) => arc.as_ref(),
        }
    }

    #[inline]
    fn as_str(&self) -> &str {
        self.as_string().as_str()
    }

    #[inline]
    fn get_mut_unique(&mut self) -> Option<&mut String> {
        match self {
            TextSlot::Owned(s) => Some(s),
            TextSlot::Shared(arc) => Arc::get_mut(arc),
        }
    }

    #[inline]
    fn unique_capacity(&self) -> usize {
        match self {
            TextSlot::Owned(s) => s.capacity(),
            TextSlot::Shared(arc) if Arc::strong_count(arc) == 1 => arc.capacity(),
            TextSlot::Shared(_) => 0,
        }
    }

    /// Copy-on-write mutable access with fallible allocation and budget check.
    /// Returns `(dst, cow_capacity_bytes)` on success or a `FAULT_*` code.
    #[inline]
    fn make_mut_checked(
        &mut self,
        extra_cap: usize,
        max_extra_budget: usize,
    ) -> Result<(&mut String, usize), u32> {
        let mut cow_extra = 0usize;
        if let TextSlot::Shared(arc) = self {
            if Arc::strong_count(arc) == 1 {
                match std::mem::replace(self, TextSlot::Owned(String::new())) {
                    TextSlot::Shared(arc) => match Arc::try_unwrap(arc) {
                        Ok(owned) => *self = TextSlot::Owned(owned),
                        Err(arc) => {
                            *self = TextSlot::Shared(arc);
                            return Err(FAULT_INVALID_VALUE);
                        }
                    },
                    TextSlot::Owned(s) => *self = TextSlot::Owned(s),
                }
            } else {
                let needed_cap = arc.len().saturating_add(extra_cap);
                if needed_cap > max_extra_budget {
                    return Err(FAULT_MEMORY);
                }
                let target_cap = if extra_cap > 0 {
                    arc.len()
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
                cloned.push_str(arc.as_str());
                cow_extra = cloned.capacity();
                *self = TextSlot::Owned(cloned);
            }
        }
        match self {
            TextSlot::Owned(s) => Ok((s, cow_extra)),
            TextSlot::Shared(_) => Err(FAULT_INVALID_VALUE),
        }
    }
}

/// Arena of runtime strings for one single-threaded JIT invocation.
///
/// Strings start as `Owned(String)` (zero extra heap allocation on creation or
/// in-place append) and lazily promote to `Shared(Rc<String>)` only when
/// `clone_slot` is called, with single-allocation copy-on-write on mutation.
#[derive(Default)]
pub struct TextArena {
    slots: Vec<TextSlot>,
    pub(in crate::cranelift_jit) len_cached: usize,
}

impl TextArena {
    #[inline]
    pub fn new() -> Self {
        Self { slots: Vec::new(), len_cached: 0 }
    }

    #[inline]
    pub fn len(&self) -> usize {
        debug_assert_eq!(self.len_cached, self.slots.len());
        self.len_cached
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len_cached == 0
    }

    #[inline]
    pub fn clear(&mut self) {
        self.slots.clear();
        self.len_cached = 0;
    }

    #[inline]
    fn reserve_one_compact(&mut self) {
        let len = self.slots.len();
        let cap = self.slots.capacity();
        if len == cap && cap < 4 {
            let _ = self.slots.try_reserve_exact(cap.max(1));
        }
    }

    #[inline]
    pub fn push(&mut self, s: String) {
        self.reserve_one_compact();
        self.slots.push(TextSlot::Owned(s));
        self.len_cached = self.slots.len();
    }

    #[inline]
    pub(super) fn push_shared(&mut self, arc: Arc<String>) {
        self.reserve_one_compact();
        self.slots.push(TextSlot::Shared(arc));
        self.len_cached = self.slots.len();
    }

    #[inline]
    pub(super) fn share_slot(&mut self, idx: usize) -> Option<Arc<String>> {
        let slot = self.slots.get_mut(idx)?;
        Some(match slot {
            TextSlot::Shared(arc) => Arc::clone(arc),
            TextSlot::Owned(s) => {
                let owned = std::mem::take(s);
                let arc = Arc::new(owned);
                let cloned = Arc::clone(&arc);
                *slot = TextSlot::Shared(arc);
                cloned
            }
        })
    }

    #[inline]
    pub fn get(&self, idx: usize) -> Option<&String> {
        self.slots.get(idx).map(TextSlot::as_string)
    }

    /// Returns `&mut String` only when uniquely owned (used by `sync_text_fast`
    /// and `text_fast_ptr` setup, which require exclusive ownership).
    #[inline]
    pub fn get_mut_unique(&mut self, idx: usize) -> Option<&mut String> {
        self.slots.get_mut(idx).and_then(TextSlot::get_mut_unique)
    }

    #[inline]
    pub fn make_mut_checked(
        &mut self,
        idx: usize,
        extra_cap: usize,
        max_extra_budget: usize,
    ) -> Result<(&mut String, usize), u32> {
        let Some(slot) = self.slots.get_mut(idx) else {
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
        if dst_idx == src_idx {
            return Err(FAULT_INVALID_VALUE);
        }
        let Ok([dst_slot, src_slot]) = self.slots.get_disjoint_mut([dst_idx, src_idx]) else {
            return Err(FAULT_INVALID_VALUE);
        };
        let suffix_len = src_slot.as_str().len();
        let (dst, cow_extra) = dst_slot.make_mut_checked(suffix_len, max_extra_budget)?;
        Ok((dst, src_slot.as_str(), cow_extra))
    }

    /// O(1) lazy shared clone of an existing slot.
    #[inline]
    pub fn clone_slot(&mut self, idx: usize) -> Option<u64> {
        let slot = self.slots.get_mut(idx)?;
        let arc = match slot {
            TextSlot::Shared(arc) => Arc::clone(arc),
            TextSlot::Owned(s) => {
                let owned = std::mem::take(s);
                let arc = Arc::new(owned);
                let cloned = Arc::clone(&arc);
                *slot = TextSlot::Shared(arc);
                cloned
            }
        };
        let id = self.slots.len() as u64;
        self.reserve_one_compact();
        self.slots.push(TextSlot::Shared(arc));
        self.len_cached = self.slots.len();
        Some(id)
    }

    /// Truncate back to `new_len`, returning the total heap capacity of uniquely
    /// owned string buffers freed by this rewind.
    #[inline]
    pub fn truncate_reclaiming_bytes(&mut self, new_len: usize) -> usize {
        if new_len >= self.slots.len() {
            return 0;
        }
        let mut freed = 0usize;
        for slot in &self.slots[new_len..] {
            freed = freed.saturating_add(slot.unique_capacity());
        }
        self.slots.truncate(new_len);
        self.len_cached = new_len;
        freed
    }

    /// Compact `self.slots` according to `remap[old_idx] -> new_idx` (`u32::MAX` = dead),
    /// shrinking excess vector capacity when `shrink` is requested and returning surviving string bytes.
    pub(super) fn compact_keep(&mut self, remap: &[u32], new_len: usize, shrink: bool) -> usize {
        debug_assert_eq!(remap.len(), self.slots.len());
        if new_len == 0 {
            self.slots.clear();
            self.len_cached = 0;
            if shrink || self.slots.capacity() > 64 {
                self.slots.shrink_to(0);
            }
            return 0;
        }
        let max_keep_cap = (new_len.saturating_mul(4)).max(64);
        if !shrink && self.slots.capacity() <= max_keep_cap {
            if new_len == self.slots.len()
                && remap.iter().enumerate().all(|(i, &d)| d as usize == i)
            {
                return self
                    .slots
                    .iter()
                    .map(|s| s.as_string().capacity())
                    .sum();
            }
            let mut monotonic = true;
            let mut expected_dst = 0u32;
            for &d in remap {
                if d != u32::MAX {
                    if d != expected_dst {
                        monotonic = false;
                        break;
                    }
                    expected_dst += 1;
                }
            }
            if monotonic && expected_dst as usize == new_len {
                let mut read_idx = 0usize;
                let mut bytes = 0usize;
                self.slots.retain(|slot| {
                    let keep = remap[read_idx] != u32::MAX;
                    read_idx += 1;
                    if keep {
                        bytes = bytes.saturating_add(slot.as_string().capacity());
                    }
                    keep
                });
                self.len_cached = self.slots.len();
                return bytes;
            }
        }
        let cap = if shrink {
            new_len
        } else {
            self.slots
                .capacity()
                .clamp(new_len.next_power_of_two(), max_keep_cap)
        };
        let mut next: Vec<Option<TextSlot>> = (0..new_len).map(|_| None).collect();
        for (old_idx, slot) in self.slots.drain(..).enumerate() {
            let dst = remap[old_idx];
            if dst != u32::MAX {
                next[dst as usize] = Some(slot);
            }
        }
        let mut out = Vec::with_capacity(cap);
        let mut bytes = 0usize;
        for item in next {
            let mut slot = item.expect("mapped live text slot");
            if shrink {
                if let Some(s) = slot.get_mut_unique() {
                    s.shrink_to_fit();
                }
            }
            bytes = bytes.saturating_add(slot.as_string().capacity());
            out.push(slot);
        }
        self.slots = out;
        self.len_cached = self.slots.len();
        bytes
    }
}

impl std::ops::Index<usize> for TextArena {
    type Output = String;

    #[inline]
    fn index(&self, idx: usize) -> &Self::Output {
        self.slots[idx].as_string()
    }
}

use celc_mir::sum_layout::{max_heap_bytes, MAX_TEXT_BYTES};

use super::{JitContext, FAULT_INVALID_VALUE, FAULT_MEMORY};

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
    resolve_string(ctx, handle).map(String::as_str)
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
    resolve_string(ctx, handle).map(|s| (s.len(), s.capacity()))
}

pub(super) fn export_shared_arc(ctx: &mut JitContext<'_>, handle: u64) -> Option<Arc<String>> {
    if handle == ctx.text_fast_handle {
        ctx.sync_text_fast();
    }
    if (handle & CONST_TEXT_TAG) != 0 {
        let idx = (handle & !CONST_TEXT_TAG) as usize;
        if !ctx.const_text_arcs.is_null() {
            let arcs = unsafe { &*ctx.const_text_arcs };
            if let Some(arc) = arcs.get(idx) {
                return Some(Arc::clone(arc));
            }
        }
        return resolve_string(ctx, handle).map(|s| Arc::new(s.clone()));
    }
    if (handle & BORROWED_TEXT_TAG) != 0 {
        return resolve_borrowed(ctx, handle).map(|s| Arc::new(s.to_owned()));
    }
    ctx.texts.share_slot(handle as usize)
}

fn resolve_string<'a>(ctx: &'a JitContext<'_>, handle: u64) -> Option<&'a String> {
    if (handle & CONST_TEXT_TAG) != 0 {
        let idx = (handle & !CONST_TEXT_TAG) as usize;
        if ctx.const_texts.is_null() {
            return None;
        }
        let pool = unsafe { &*ctx.const_texts };
        pool.get(idx)
    } else {
        ctx.texts.get(handle as usize)
    }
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
            ctx.fault = FAULT_INVALID_VALUE;
            None
        })
    } else {
        usize::try_from(raw).ok().or_else(|| {
            ctx.fault = FAULT_INVALID_VALUE;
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
    if !check_mem(ctx, std::mem::size_of::<TextSlot>()) {
        return 0;
    }
    let Some(id) = ctx.texts.clone_slot(handle as usize) else {
        ctx.fault = FAULT_INVALID_VALUE;
        return 0;
    };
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
        (Some(a), Some(b)) => u8::from(a == b),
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
    let limit = if is_inline_text != 0 { MAX_TEXT_BYTES } else { max_heap_bytes() };
    if moved != 0 && left & IMMUTABLE_TEXT_TAGS == 0 && left != right {
        let idx = left as usize;
        let (Some(dst_len), Some(suffix_len)) = (
            ctx.texts.get(idx).map(String::len),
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
            match pool.and_then(|p| p.get((right & !CONST_TEXT_TAG) as usize)).map(String::as_str) {
                Some(suffix) => ctx
                    .texts
                    .make_mut_checked(idx, suffix.len(), avail_budget)
                    .map(|(dst, cow_extra)| (dst, suffix, cow_extra)),
                None => Err(FAULT_INVALID_VALUE),
            }
        } else if right & BORROWED_TEXT_TAG != 0 {
            let bidx = (right & !BORROWED_TEXT_TAG) as usize;
            let borrowed = ctx.borrowed_texts.get(..ctx.borrowed_texts_len).and_then(|s| s.get(bidx)).copied().map(|bt| {
                if bt.len == 0 { "" } else { unsafe { std::str::from_utf8_unchecked(std::slice::from_raw_parts(bt.ptr, bt.len)) } }
            });
            match borrowed {
                Some(suffix) => ctx
                    .texts
                    .make_mut_checked(idx, suffix.len(), avail_budget)
                    .map(|(dst, cow_extra)| (dst, suffix, cow_extra)),
                None => Err(FAULT_INVALID_VALUE),
            }
        } else {
            ctx.texts.make_mut_and_str_checked(idx, right as usize, avail_budget)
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
            let projected = ctx.heap_bytes.saturating_add(cow_extra).saturating_add(needed_grow);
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
        ctx.string_key_cache[idx % super::map::KEY_CACHE_SIZE] = None;
        if extra != 0 && !check_mem(ctx, extra) { return 0; }
        return left;
    }
    let (Some(l_len), Some(r_len)) = (resolve_str(ctx, left).map(str::len), resolve_str(ctx, right).map(str::len)) else {
        ctx.fault = FAULT_INVALID_VALUE;
        return 0;
    };
    let Some(total) = l_len.checked_add(r_len).filter(|&n| n <= limit) else {
        ctx.fault = FAULT_INVALID_VALUE;
        return 0;
    };
    if !precheck_mem(ctx, total) {
        return 0;
    }
    let avail = available_mem_budget(ctx);
    let alloc_cap = total
        .max(l_len.saturating_mul(2))
        .min(limit)
        .min(avail)
        .max(total);
    let Some(mut out) = try_alloc_string(ctx, alloc_cap) else { return 0; };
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

/// Append a UTF-8 literal embedded by the compiler in one machine word.
/// # Safety
/// The low `count` bytes in little-endian order must be a complete UTF-8 string.
pub(super) unsafe extern "C" fn jit_text_append_word(raw: *mut JitContext, left: u64, word: u64, count: u8) -> u64 {
    let ctx = unsafe { &mut *raw };
    ctx.sync_text_fast();
    let bytes = word.to_le_bytes();
    let Some(prefix) = bytes.get(..usize::from(count)) else {
        ctx.fault = FAULT_INVALID_VALUE;
        return 0;
    };
    let suffix = unsafe { std::str::from_utf8_unchecked(prefix) };
    if left & IMMUTABLE_TEXT_TAGS != 0 {
        let Some(src_len) = resolve_str(ctx, left).map(str::len) else { ctx.fault = FAULT_INVALID_VALUE; return 0; };
        let len = src_len + suffix.len();
        if len > max_heap_bytes() { ctx.fault = FAULT_INVALID_VALUE; return 0; }
        let Some(mut text) = try_alloc_string(ctx, len) else { return 0; };
        let Some(src) = resolve_str(ctx, left) else { ctx.fault = FAULT_INVALID_VALUE; return 0; };
        text.push_str(src);
        text.push_str(suffix);
        if !check_mem(ctx, text.capacity()) { return 0; }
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
    let Some(len) = ctx.texts.get(index).map(String::len) else {
        ctx.fault = FAULT_INVALID_VALUE;
        return 0;
    };
    let new_len = len + suffix.len();
    if new_len > max_heap_bytes() { ctx.fault = FAULT_INVALID_VALUE; return 0; }
    let avail_budget = available_mem_budget(ctx);
    let (dst, cow_extra) = match ctx.texts.make_mut_checked(index, bytes.len(), avail_budget) {
        Ok(v) => v,
        Err(fault) => {
            ctx.fault = fault;
            return 0;
        }
    };
    ctx.string_key_cache[index % super::map::KEY_CACHE_SIZE] = None;
    let capacity = dst.capacity();
    let grow_extra = if capacity - len >= bytes.len() {
        // The spare allocation holds the full word. Only the literal's valid
        // prefix becomes part of the string; subsequent appends overwrite the rest.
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
    if total_extra != 0 && !check_mem(ctx, total_extra) { return 0; }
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
    let Some(slice_len) = resolve_str(ctx, handle).and_then(|s| s.get(start..end)).map(str::len)
    else {
        ctx.fault = FAULT_INVALID_VALUE;
        return 0;
    };
    if !precheck_mem(ctx, slice_len) {
        return 0;
    }
    let Some(mut sliced) = try_alloc_string(ctx, slice_len) else {
        return 0;
    };
    let Some(src_slice) = resolve_str(ctx, handle).and_then(|s| s.get(start..end)) else {
        ctx.fault = FAULT_INVALID_VALUE;
        return 0;
    };
    sliced.push_str(src_slice);
    if !check_mem(ctx, sliced.capacity()) {
        return 0;
    }
    let id = ctx.texts.len() as u64;
    ctx.texts.push(sliced);
    id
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
    let Some(src) = resolve_str(ctx, handle) else {
        ctx.fault = FAULT_INVALID_VALUE;
        return 0;
    };
    let actual = req_len.min(src.len());
    if src.get(..actual).is_none() {
        ctx.fault = FAULT_INVALID_VALUE;
        return 0;
    }
    if !precheck_mem(ctx, actual) {
        return 0;
    }
    let Some(mut prefix) = try_alloc_string(ctx, actual) else {
        return 0;
    };
    let Some(src_prefix) = resolve_str(ctx, handle).and_then(|s| s.get(..actual)) else {
        ctx.fault = FAULT_INVALID_VALUE;
        return 0;
    };
    prefix.push_str(src_prefix);
    if !check_mem(ctx, prefix.capacity()) {
        return 0;
    }
    let id = ctx.texts.len() as u64;
    ctx.texts.push(prefix);
    id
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
    for slot in &mut ctx.string_key_cache {
        if let Some((h, _)) = *slot {
            if (h & IMMUTABLE_TEXT_TAGS) == 0 && (h as usize) >= saved_text_len {
                *slot = None;
            }
        }
    }
}

pub(super) extern "C" fn jit_text_mark(ctx: *mut JitContext) -> u64 {
    let ctx = unsafe { &*ctx };
    ctx.texts.len() as u64
}

pub(super) extern "C" fn jit_text_rewind(ctx: *mut JitContext, saved_text_len: u64) {
    let ctx = unsafe { &mut *ctx };
    rewind_texts(ctx, saved_text_len as usize);
}

/// `query`: 0 = Contains, 1 = StartsWith, 2 = EndsWith, 3 = Find (writes index to `ctx.wide_tmp[0]`).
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
