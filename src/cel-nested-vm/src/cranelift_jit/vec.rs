//! Managed `Vec<T>` arena runtime helpers for Tier 1 Cranelift JIT.
//!
//! Each `Vec<T>` is a `u64` index into `JitContext::vecs`, storing flattened
//! `u64` element slots in either an owned `ArenaVec<u64>` or a zero-copy
//! `Rc<ArenaVec<u64>>` slice view (`VecStorage::Shared`). All buffers are
//! dropped automatically when `JitContext` drops, enforcing `sequence_capacity`
//! and `max_memory_bytes`.

use super::arena::{Arena, ArenaVec};
use super::{JitContext, FAULT_INVALID_VALUE, FAULT_MEMORY, FAULT_NONE};
use std::ops::Range;
use std::sync::Arc;

const SLICE_VIEW_OVERHEAD_BYTES: usize =
    std::mem::size_of::<JitVec>() + std::mem::size_of::<JitVecHeader>();

#[repr(C)]
#[derive(Clone, Copy)]
pub(super) struct VecHeader<T = u8> {
    pub ptr: *const T,
    pub len: u64,
}

/// Packed 16-byte vector header shared between Rust and Cranelift JIT fast paths.
/// `len` (+8) and `fast_cap` (+12) share the same cache line as `ptr` (+0), eliminating
/// a separate capacity array load on `WithIndex`, `VecPop`, and `VecPush`.
#[repr(C)]
#[derive(Clone, Copy)]
pub(super) struct JitVecHeader {
    pub ptr: *const u64,
    pub len: u32,
    pub fast_cap: u32,
}

pub(super) enum VecStorage {
    Owned(ArenaVec<u64>),
    Shared {
        buf: Arc<ArenaVec<u64>>,
        start: usize,
        end: usize,
    },
}

impl VecStorage {
    #[inline]
    pub(super) fn len(&self) -> usize {
        match self {
            Self::Owned(v) => v.len(),
            Self::Shared { start, end, .. } => end - start,
        }
    }

    #[inline]
    pub(super) fn as_ptr(&self) -> *const u64 {
        match self {
            Self::Owned(v) => v.as_ptr(),
            // Invariant: start <= end <= buf.len(), so add(start) stays in-bounds.
            Self::Shared { buf, start, .. } => unsafe { buf.as_ptr().add(*start) },
        }
    }

    #[inline]
    pub(super) fn as_slice(&self) -> &[u64] {
        match self {
            Self::Owned(v) => v.as_slice(),
            Self::Shared { buf, start, end } => &buf[*start..*end],
        }
    }

    #[inline]
    pub(super) fn owned_capacity(&self) -> usize {
        match self {
            Self::Owned(v) => v.capacity(),
            Self::Shared { .. } => 0,
        }
    }

    #[inline]
    pub(super) fn readable_cap(&self) -> usize {
        match self {
            Self::Owned(v) => v.capacity(),
            Self::Shared { start, end, .. } => end - start,
        }
    }

    #[inline]
    pub(super) fn is_shared(&self) -> bool {
        matches!(self, Self::Shared { .. })
    }

    #[inline]
    pub(super) fn as_owned_mut(&mut self) -> Option<&mut ArenaVec<u64>> {
        match self {
            Self::Owned(v) => Some(v),
            Self::Shared { .. } => None,
        }
    }

    #[inline]
    pub(super) fn take_owned(&mut self) -> Option<ArenaVec<u64>> {
        if self.is_shared() {
            return None;
        }
        match std::mem::replace(self, Self::Owned(ArenaVec::new_in(Arena))) {
            Self::Owned(v) => Some(v),
            Self::Shared { .. } => None,
        }
    }
}

pub(super) struct JitVec {
    pub elem_slots: usize,
    pub elem_shape_id: u32,
    pub max_len: usize,
    pub capacity: usize,
    pub data: VecStorage,
}

enum SavedSlots {
    Inline([u64; 16], usize),
    Heap(Vec<u64>),
}

impl SavedSlots {
    #[inline]
    fn copy_from(src: &[u64]) -> Self {
        if src.len() <= 16 {
            let mut buf = [0u64; 16];
            buf[..src.len()].copy_from_slice(src);
            Self::Inline(buf, src.len())
        } else {
            Self::Heap(src.to_vec())
        }
    }
    #[inline]
    fn as_slice(&self) -> &[u64] {
        match self {
            Self::Inline(buf, n) => &buf[..*n],
            Self::Heap(v) => v.as_slice(),
        }
    }
    #[inline]
    fn as_mut_slice(&mut self) -> &mut [u64] {
        match self {
            Self::Inline(buf, n) => &mut buf[..*n],
            Self::Heap(v) => v.as_mut_slice(),
        }
    }
}

#[inline]
fn fast_cap(v: &JitVec) -> u64 {
    match &v.data {
        VecStorage::Owned(buf) => v.max_len.min(buf.capacity() / v.elem_slots) as u64,
        // Shared slice views report 0 fast capacity so inline push / WithIndex / VecPop
        // always route through the CoW runtime helper before writing.
        VecStorage::Shared { .. } => 0,
    }
}

#[inline]
fn sync_logical_cap(mut cap: usize, len: usize, max_len: usize) -> usize {
    while cap < len {
        cap = cap.saturating_mul(2).max(4).min(max_len);
        if cap == max_len {
            break;
        }
    }
    cap
}

#[inline]
pub(super) fn sync_vec_len(ctx: &mut JitContext, idx: usize) {
    if let (Some(v), Some(h)) = (ctx.vecs.get_mut(idx), ctx.vec_headers.get(idx)) {
        let len = h.len as usize;
        let Some(target) = len.checked_mul(v.elem_slots) else {
            debug_assert!(false, "sync_vec_len overflow");
            ctx.fault = FAULT_INVALID_VALUE;
            return;
        };
        match &mut v.data {
            VecStorage::Owned(buf) => {
                if buf.len() != target {
                    debug_assert!(target <= buf.capacity());
                    if target <= buf.capacity() {
                        unsafe { buf.set_len(target); }
                    } else {
                        ctx.fault = FAULT_INVALID_VALUE;
                        return;
                    }
                }
            }
            VecStorage::Shared { start, end, .. } => {
                if *end - *start != target {
                    debug_assert!(false, "sync_vec_len modified shared slice header");
                    ctx.fault = FAULT_INVALID_VALUE;
                    return;
                }
            }
        }
        if len > v.capacity {
            v.capacity = sync_logical_cap(v.capacity, len, v.max_len);
        }
    }
}

#[inline]
pub(super) fn sync_all_vec_lens(ctx: &mut JitContext) {
    let mut invalid = false;
    for (v, h) in ctx.vecs.iter_mut().zip(ctx.vec_headers.iter()) {
        let len = h.len as usize;
        let Some(target) = len.checked_mul(v.elem_slots) else {
            debug_assert!(false, "sync_all_vec_lens overflow");
            invalid = true;
            continue;
        };
        match &mut v.data {
            VecStorage::Owned(buf) => {
                if buf.len() != target {
                    debug_assert!(target <= buf.capacity());
                    if target <= buf.capacity() {
                        unsafe { buf.set_len(target); }
                    } else {
                        invalid = true;
                        continue;
                    }
                }
            }
            VecStorage::Shared { start, end, .. } => {
                if *end - *start != target {
                    debug_assert!(false, "sync_all_vec_lens modified shared slice header");
                    invalid = true;
                    continue;
                }
            }
        }
        if len > v.capacity {
            v.capacity = sync_logical_cap(v.capacity, len, v.max_len);
        }
    }
    if invalid {
        ctx.fault = FAULT_INVALID_VALUE;
    }
}

#[inline(always)]
fn fast_cap_u32(v: &JitVec) -> u32 {
    fast_cap(v).min(u64::from(u32::MAX)) as u32
}

#[inline]
pub(super) fn make_vec_header(v: &JitVec) -> JitVecHeader {
    JitVecHeader {
        ptr: v.data.as_ptr(),
        len: v.len() as u32,
        fast_cap: fast_cap_u32(v),
    }
}

pub(super) fn push_vec(ctx: &mut JitContext, v: JitVec) -> u64 {
    let hdr = JitVecHeader {
        ptr: v.data.as_ptr(),
        len: v.len() as u32,
        fast_cap: fast_cap_u32(&v),
    };
    let len = ctx.vecs.len();
    let cap = ctx.vecs.capacity();
    if len == cap && cap < 4 {
        let add = cap.max(1);
        let _ = ctx.vecs.try_reserve_exact(add);
        let _ = ctx.vec_headers.try_reserve_exact(add);
    }
    let id = len as u64;
    ctx.vecs.push(v);
    ctx.vec_headers.push(hdr);
    ctx.vec_headers_ptr = ctx.vec_headers.as_ptr();
    id
}

/// Promote a flat-element `JitVec` to `VecStorage::Shared` (`fast_cap = 0` CoW) and return an
/// `O(1)` shared `Arc<ArenaVec<u64>>` slice view without copying payload words.
pub(super) type SharedFlatVecView = (usize, usize, Arc<ArenaVec<u64>>, usize, usize);

pub(super) fn share_flat_storage(
    ctx: &mut JitContext,
    idx: usize,
) -> Option<SharedFlatVecView> {
    sync_vec_len(ctx, idx);
    if ctx.fault != FAULT_NONE {
        return None;
    }
    let v = ctx.vecs.get_mut(idx)?;
    let elem_slots = v.elem_slots;
    let logical_cap = v.cap_elems().max(v.len());
    let (arc, start, end) = match &mut v.data {
        VecStorage::Shared { buf, start, end } => (Arc::clone(buf), *start, *end),
        VecStorage::Owned(owned) => {
            let taken = std::mem::replace(owned, ArenaVec::new_in(Arena));
            let end = taken.len();
            let arc = Arc::new(taken);
            let cloned = Arc::clone(&arc);
            v.data = VecStorage::Shared {
                buf: arc,
                start: 0,
                end,
            };
            (cloned, 0, end)
        }
    };
    sync_vec_header(ctx, idx);
    Some((elem_slots, logical_cap, arc, start, end))
}

pub(super) fn sync_vec_header(ctx: &mut JitContext, idx: usize) {
    let v = &ctx.vecs[idx];
    let len = v.len();
    debug_assert!(len <= u32::MAX as usize, "JitVec length {len} exceeds u32::MAX");
    ctx.vec_headers[idx] = JitVecHeader {
        ptr: v.data.as_ptr(),
        len: len as u32,
        fast_cap: fast_cap_u32(v),
    };
}

impl JitVec {
    #[inline]
    pub(super) fn len(&self) -> usize {
        self.data.len() / self.elem_slots
    }
    #[inline]
    pub(super) fn cap_elems(&self) -> usize {
        self.capacity
    }
    #[inline]
    pub(super) fn header(&self) -> JitVecHeader {
        let len = self.len();
        debug_assert!(len <= u32::MAX as usize, "JitVec length {len} exceeds u32::MAX");
        JitVecHeader {
            ptr: self.data.as_ptr(),
            len: len as u32,
            fast_cap: fast_cap_u32(self),
        }
    }
}

/// Detach a `Shared` slice view into a uniquely owned `ArenaVec<u64>`,
/// allocating room for `cur_len + extra_words` in a single allocation and
/// cloning any owned child handles. Leaves `ctx.vecs[idx]` untouched on fault.
fn ensure_owned(ctx: &mut JitContext, idx: usize, extra_words: usize) -> bool {
    let (can_unwrap, cur_len) = match &ctx.vecs[idx].data {
        VecStorage::Owned(_) => return true,
        VecStorage::Shared { buf, start, end } => (
            Arc::strong_count(buf) == 1 && *start == 0 && *end == buf.len(),
            *end - *start,
        ),
    };
    if can_unwrap {
        let taken = std::mem::replace(
            &mut ctx.vecs[idx].data,
            VecStorage::Owned(ArenaVec::new_in(Arena)),
        );
        if let VecStorage::Shared { buf, .. } = taken {
            match Arc::try_unwrap(buf) {
                Ok(owned) => {
                    ctx.vecs[idx].data = VecStorage::Owned(owned);
                    sync_vec_header(ctx, idx);
                    return true;
                }
                Err(buf) => {
                    let end = buf.len();
                    ctx.vecs[idx].data = VecStorage::Shared { buf, start: 0, end };
                    ctx.fault = FAULT_INVALID_VALUE;
                    return false;
                }
            }
        }
    }
    let Some(target_words) = cur_len.checked_add(extra_words) else {
        ctx.fault = FAULT_MEMORY;
        return false;
    };
    let alloc_words = if extra_words > 0 {
        let max_words = ctx.vecs[idx].max_len.saturating_mul(ctx.vecs[idx].elem_slots);
        let doubled = cur_len.saturating_mul(2).max(target_words).min(max_words);
        let budget_words = if ctx.max_memory_bytes == usize::MAX {
            doubled
        } else {
            ctx.max_memory_bytes.saturating_sub(ctx.heap_bytes) / std::mem::size_of::<u64>()
        };
        doubled.min(budget_words).max(target_words)
    } else {
        target_words
    };
    let Some(mut owned) = try_alloc_words(ctx, alloc_words) else {
        return false;
    };
    owned.extend_from_slice(ctx.vecs[idx].data.as_slice());
    let elem_slots = ctx.vecs[idx].elem_slots;
    let elem_shape_id = ctx.vecs[idx].elem_shape_id;
    if clone_children(ctx, &mut owned, elem_slots, elem_shape_id).is_none() {
        return false;
    }
    ctx.vecs[idx].data = VecStorage::Owned(owned);
    sync_vec_header(ctx, idx);
    true
}

/// Copy a range of flattened slots, detaching each owned element from the source.
fn copy_elements(ctx: &mut JitContext, src: usize, range: Range<usize>, shape_id: u32) -> Option<ArenaVec<u64>> {
    let elem_slots = ctx.vecs[src].elem_slots;
    let mut data = try_alloc_words(ctx, range.len())?;
    data.extend_from_slice(&ctx.vecs[src].data.as_slice()[range]);
    clone_children(ctx, &mut data, elem_slots, shape_id)?;
    Some(data)
}

fn clone_children(ctx: &mut JitContext, data: &mut [u64], elem_slots: usize, shape_id: u32) -> Option<()> {
    if !super::deep_clone_slice_by_id(ctx, shape_id, data, elem_slots) {
        return None;
    }
    Some(())
}

fn grown_capacity(capacity: usize, needed: usize, max_len: usize) -> Option<usize> {
    // JitVecHeader stores `len` as `u32`; clamp `max_len` so growth faults cleanly instead of truncating.
    let max_len = max_len.min(u32::MAX as usize);
    if needed > max_len {
        return None;
    }
    Some(if needed <= capacity {
        capacity
    } else {
        capacity.saturating_mul(2).max(4).max(needed).min(max_len)
    })
}

fn check_mem(ctx: &mut JitContext, extra_bytes: usize) -> bool {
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

fn parse_index(ctx: &mut JitContext, raw: u64, is_signed: u8) -> Option<usize> {
    if is_signed != 0 {
        let s = raw as i64;
        if s < 0 {
            ctx.fault = FAULT_INVALID_VALUE;
            return None;
        }
        Some(s as usize)
    } else {
        usize::try_from(raw).ok().or_else(|| {
            ctx.fault = FAULT_INVALID_VALUE;
            None
        })
    }
}

pub(super) fn try_alloc_words(ctx: &mut JitContext, words: usize) -> Option<ArenaVec<u64>> {
    let Some(bytes) = words.checked_mul(8) else {
        ctx.fault = FAULT_MEMORY;
        return None;
    };
    if !check_mem(ctx, bytes) {
        return None;
    }
    let data = if let Some(mut recycled) = ctx.recycled_vec.take() {
        recycled.clear();
        if words > recycled.capacity() && recycled.try_reserve(words).is_err() {
            ctx.heap_bytes = ctx.heap_bytes.saturating_sub(bytes);
            ctx.fault = FAULT_MEMORY;
            return None;
        }
        recycled
    } else {
        let mut d = ArenaVec::new_in(Arena);
        if d.try_reserve_exact(words).is_err() {
            ctx.heap_bytes = ctx.heap_bytes.saturating_sub(bytes);
            ctx.fault = FAULT_MEMORY;
            return None;
        }
        d
    };
    Some(data)
}

fn try_reserve_extra(ctx: &mut JitContext, idx: usize, extra_words: usize) -> bool {
    if !ensure_owned(ctx, idx, extra_words) {
        return false;
    }
    let Some(buf) = ctx.vecs[idx].data.as_owned_mut() else {
        ctx.fault = FAULT_INVALID_VALUE;
        return false;
    };
    let cur_len = buf.len();
    let old_cap = buf.capacity();
    let Some(target_len) = cur_len.checked_add(extra_words) else {
        ctx.fault = FAULT_MEMORY;
        return false;
    };
    if target_len <= old_cap {
        return true;
    }
    ctx.sync_pure_heap_bytes();
    let available = ctx.max_memory_bytes.saturating_sub(ctx.heap_bytes) / 8;
    if target_len - old_cap > available {
        ctx.fault = FAULT_MEMORY;
        return false;
    }
    let preferred = old_cap.saturating_mul(2).max(128).max(target_len);
    let capacity = if preferred - old_cap <= available { preferred } else { target_len };
    let Some(buf) = ctx.vecs[idx].data.as_owned_mut() else {
        ctx.fault = FAULT_INVALID_VALUE;
        return false;
    };
    if buf.try_reserve_exact(capacity - cur_len).is_err() {
        ctx.fault = FAULT_MEMORY;
        return false;
    }
    ctx.heap_bytes += (capacity - old_cap) * 8;
    sync_vec_header(ctx, idx);
    true
}

pub(super) extern "C" fn jit_vec_new(
    ctx: *mut JitContext,
    elem_slots: u32,
    max_len: u64,
    cap_raw: u64,
    is_signed: u8,
    elem_shape_id: u32,
) -> u64 {
    let ctx = unsafe { &mut *ctx };
    let Some(cap) = parse_index(ctx, cap_raw, is_signed) else {
        return 0;
    };
    let max_len = (max_len as usize).min(u32::MAX as usize);
    if cap > max_len {
        ctx.fault = FAULT_INVALID_VALUE;
        return 0;
    }
    let slots = elem_slots as usize;
    let Some(words) = cap.checked_mul(slots) else {
        ctx.fault = FAULT_MEMORY;
        return 0;
    };
    let data = if let Some(recycled) = ctx.recycled_vec.take() {
        if recycled.capacity() >= words {
            let bytes = recycled.capacity().saturating_mul(8);
            if !check_mem(ctx, bytes) {
                ctx.recycled_vec = Some(recycled);
                return 0;
            }
            recycled
        } else {
            ctx.recycled_vec = Some(recycled);
            let Some(data) = try_alloc_words(ctx, words) else {
                return 0;
            };
            data
        }
    } else {
        let Some(data) = try_alloc_words(ctx, words) else {
            return 0;
        };
        data
    };
    push_vec(
        ctx,
        JitVec {
            elem_slots: slots,
            elem_shape_id,
            max_len,
            capacity: cap,
            data: VecStorage::Owned(data),
        },
    )
}

pub(super) extern "C" fn jit_vec_clone(ctx: *mut JitContext, handle: u64) -> u64 {
    let ctx = unsafe { &mut *ctx };
    let idx = handle as usize;
    sync_vec_len(ctx, idx);
    let Some((words, elem_slots, elem_shape_id, max_len, capacity)) =
        ctx.vecs.get(idx).map(|v| (v.data.len(), v.elem_slots, v.elem_shape_id, v.max_len, v.capacity))
    else {
        ctx.fault = FAULT_INVALID_VALUE;
        return 0;
    };
    // W2-02: O(1) CoW Rc share for larger vectors (> 16 words); keep small vectors inline-owned.
    if words > 16 {
        if !check_mem(ctx, SLICE_VIEW_OVERHEAD_BYTES) {
            return 0;
        }
        let shared_storage = match &ctx.vecs[idx].data {
            VecStorage::Shared { buf, start, end } => VecStorage::Shared {
                buf: Arc::clone(buf),
                start: *start,
                end: *end,
            },
            VecStorage::Owned(_) => {
                let taken = std::mem::replace(
                    &mut ctx.vecs[idx].data,
                    VecStorage::Owned(ArenaVec::new_in(Arena)),
                );
                let owned = match taken {
                    VecStorage::Owned(v) => v,
                    VecStorage::Shared { .. } => unreachable!(),
                };
                let rc = Arc::new(owned);
                ctx.vecs[idx].data = VecStorage::Shared {
                    buf: Arc::clone(&rc),
                    start: 0,
                    end: words,
                };
                sync_vec_header(ctx, idx);
                VecStorage::Shared {
                    buf: rc,
                    start: 0,
                    end: words,
                }
            }
        };
        return push_vec(
            ctx,
            JitVec {
                elem_slots,
                elem_shape_id,
                max_len,
                capacity,
                data: shared_storage,
            },
        );
    }
    let data = if words == 0 {
        ArenaVec::new_in(Arena)
    } else {
        let Some(mut buf) = try_alloc_words(ctx, words) else {
            return 0;
        };
        unsafe {
            std::ptr::copy_nonoverlapping(
                ctx.vecs[idx].data.as_ptr(),
                buf.as_mut_ptr(),
                words,
            );
            buf.set_len(words);
        }
        buf
    };
    push_vec(
        ctx,
        JitVec {
            elem_slots,
            elem_shape_id,
            max_len,
            capacity,
            data: VecStorage::Owned(data),
        },
    )
}

pub(super) extern "C" fn jit_vec_len(ctx: *mut JitContext, handle: u64) -> u64 {
    let ctx = unsafe { &*ctx };
    ctx.vec_headers.get(handle as usize).map_or(0, |h| u64::from(h.len))
}

pub(super) extern "C" fn jit_vec_cap(ctx: *mut JitContext, handle: u64) -> u64 {
    let ctx = unsafe { &*ctx };
    let idx = handle as usize;
    match (ctx.vecs.get(idx), ctx.vec_headers.get(idx)) {
        (Some(v), Some(h)) => sync_logical_cap(v.capacity, h.len as usize, v.max_len) as u64,
        (Some(v), None) => v.cap_elems() as u64,
        _ => 0,
    }
}

/// Fast path for 1-slot element `Vec<u64>` / `Vec<i64>` / `Vec<f64>` push.
pub(super) extern "C" fn jit_vec_push1(
    ctx: *mut JitContext,
    handle: u64,
    val: u64,
    moved: u8,
) -> u64 {
    let ctx = unsafe { &mut *ctx };
    sync_vec_len(ctx, handle as usize);
    let idx = handle as usize;
    let Some(vector) = ctx.vecs.get_mut(idx) else {
        ctx.fault = FAULT_INVALID_VALUE;
        return 0;
    };
    let len = vector.data.len();
    let max_len = vector.max_len;
    // Both capacities already cover this append. A clone can have less
    // physical storage than its language-visible capacity, so check both.
    // Shared slice views report owned_capacity() == 0 and route to try_reserve_extra.
    if moved != 0 && len < vector.capacity && len < vector.data.owned_capacity() {
        if let VecStorage::Owned(buf) = &mut vector.data {
            buf.push(val);
            ctx.vec_headers[idx].len = (len + 1) as u32;
            return handle;
        }
    }
    let Some(new_logical_cap) = grown_capacity(vector.capacity, len + 1, max_len) else {
        ctx.fault = FAULT_INVALID_VALUE;
        return 0;
    };
    if moved != 0 {
        if !try_reserve_extra(ctx, idx, 1) {
            return 0;
        }
        let vector = &mut ctx.vecs[idx];
        let Some(buf) = vector.data.as_owned_mut() else {
            ctx.fault = FAULT_INVALID_VALUE;
            return 0;
        };
        buf.push(val);
        vector.capacity = new_logical_cap;
        ctx.vec_headers[idx] = JitVecHeader {
            ptr: vector.data.as_ptr(),
            len: (len + 1) as u32,
            fast_cap: fast_cap_u32(vector),
        };
        handle
    } else {
        let elem_shape_id = ctx.vecs[idx].elem_shape_id;
        let Some(mut data) = try_alloc_words(ctx, len + 1) else {
            return 0;
        };
        data.extend_from_slice(ctx.vecs[idx].data.as_slice());
        if clone_children(ctx, &mut data, 1, elem_shape_id).is_none() {
            return 0;
        }
        data.push(val);
        push_vec(
            ctx,
            JitVec {
                elem_slots: 1,
                elem_shape_id,
                max_len,
                capacity: new_logical_cap,
                data: VecStorage::Owned(data),
            },
        )
    }
}

#[inline]
unsafe fn append_reserved_slots(data: &mut ArenaVec<u64>, scratch: &[u64], slots: usize) {
    let words = &scratch[..slots];
    let len = data.len();
    debug_assert!(slots <= data.capacity() - len);
    // The caller made room for all words and the ABI scratch is separate.
    // Fixed lengths let LLVM emit loads/stores for common record widths.
    unsafe {
        let dest = data.as_mut_ptr().add(len);
        match slots {
            2 => dest.copy_from_nonoverlapping(words.as_ptr(), 2),
            3 => dest.copy_from_nonoverlapping(words.as_ptr(), 3),
            4 => dest.copy_from_nonoverlapping(words.as_ptr(), 4),
            _ => dest.copy_from_nonoverlapping(words.as_ptr(), slots),
        }
        data.set_len(len + slots);
    }
}

#[cfg(test)]
#[test]
fn packed_appends_preserve_the_prefix_across_reallocation() {
    let mut data = ArenaVec::new_in(Arena);
    let mut expected = Vec::new();
    for width in [2, 3, 4, 7].into_iter().cycle().take(64) {
        let scratch = std::array::from_fn::<_, 8, _>(|i| (data.len() + i) as u64);
        data.reserve(width);
        unsafe { append_reserved_slots(&mut data, &scratch, width); }
        expected.extend_from_slice(&scratch[..width]);
        assert_eq!(data.as_slice(), expected);
    }
}

/// Exclusive packed append. Its new length is also the result of an immediately
/// following Len. Zero is reserved for failure (a successful append is nonempty).
pub(super) extern "C" fn jit_vec_push_tmp_len(ctx: *mut JitContext, handle: u64) -> u64 {
    let ctx = unsafe { &mut *ctx };
    sync_vec_len(ctx, handle as usize);
    let idx = handle as usize;
    let Some(vector) = ctx.vecs.get_mut(idx) else {
        ctx.fault = FAULT_INVALID_VALUE;
        return 0;
    };
    let len = ctx.vec_headers[idx].len as usize;
    let slots = vector.elem_slots;
    let next_len = len + 1;
    let has_owned_space = matches!(
        &vector.data,
        VecStorage::Owned(buf) if slots <= buf.capacity() - buf.len()
    );
    if has_owned_space {
        if next_len > vector.capacity {
            let Some(capacity) = grown_capacity(vector.capacity, next_len, vector.max_len) else {
                ctx.fault = FAULT_INVALID_VALUE;
                return 0;
            };
            vector.capacity = capacity;
            ctx.vec_headers[idx].fast_cap = fast_cap_u32(vector);
        }
        if let VecStorage::Owned(buf) = &mut vector.data {
            unsafe { append_reserved_slots(buf, &ctx.vec_tmp, slots); }
        }
        ctx.vec_headers[idx].len = next_len as u32;
        return next_len as u64;
    }
    let Some(capacity) = grown_capacity(vector.capacity, next_len, vector.max_len) else {
        ctx.fault = FAULT_INVALID_VALUE;
        return 0;
    };
    let saved = if vector.data.is_shared() {
        Some(SavedSlots::copy_from(&ctx.vec_tmp[..slots]))
    } else {
        None
    };
    if !try_reserve_extra(ctx, idx, slots) { return 0; }
    let scratch: &[u64] = match &saved {
        Some(s) => s.as_slice(),
        None => &ctx.vec_tmp,
    };
    let vector = &mut ctx.vecs[idx];
    let Some(buf) = vector.data.as_owned_mut() else {
        ctx.fault = FAULT_INVALID_VALUE;
        return 0;
    };
    // try_reserve_extra checked the quota and ensured physical space.
    unsafe { append_reserved_slots(buf, scratch, slots); }
    vector.capacity = capacity;
    sync_vec_header(ctx, idx);
    next_len as u64
}

/// Fast register-argument push for 2-slot elements (e.g. `Vec<Term>`), avoiding `ctx.vec_tmp`.
pub(super) extern "C" fn jit_vec_push2(
    ctx: *mut JitContext,
    handle: u64,
    v0: u64,
    v1: u64,
    moved: u8,
) -> u64 {
    let ctx = unsafe { &mut *ctx };
    let idx = handle as usize;
    if moved != 0 {
        sync_vec_len(ctx, idx);
        let Some(vector) = ctx.vecs.get_mut(idx) else {
            ctx.fault = FAULT_INVALID_VALUE;
            return 0;
        };
        let len = ctx.vec_headers[idx].len as usize;
        let next_len = len + 1;
        let has_owned_space = matches!(
            &vector.data,
            VecStorage::Owned(buf) if 2 <= buf.capacity() - buf.len()
        );
        if has_owned_space {
            if next_len > vector.capacity {
                let Some(capacity) = grown_capacity(vector.capacity, next_len, vector.max_len) else {
                    ctx.fault = FAULT_INVALID_VALUE;
                    return 0;
                };
                vector.capacity = capacity;
                ctx.vec_headers[idx].fast_cap = fast_cap_u32(vector);
            }
            if let VecStorage::Owned(buf) = &mut vector.data {
                buf.push(v0);
                buf.push(v1);
            }
            ctx.vec_headers[idx].len = next_len as u32;
            return handle;
        }
        let Some(capacity) = grown_capacity(vector.capacity, next_len, vector.max_len) else {
            ctx.fault = FAULT_INVALID_VALUE;
            return 0;
        };
        if !try_reserve_extra(ctx, idx, 2) {
            return 0;
        }
        let vector = &mut ctx.vecs[idx];
        let Some(buf) = vector.data.as_owned_mut() else {
            ctx.fault = FAULT_INVALID_VALUE;
            return 0;
        };
        buf.push(v0);
        buf.push(v1);
        vector.capacity = capacity;
        sync_vec_header(ctx, idx);
        return handle;
    }
    ctx.vec_tmp[0] = v0;
    ctx.vec_tmp[1] = v1;
    jit_vec_push_tmp(ctx, handle, moved)
}

/// Generic multi-slot push reading element slots from `ctx.vec_tmp[..elem_slots]`.
pub(super) extern "C" fn jit_vec_push_tmp(ctx: *mut JitContext, handle: u64, moved: u8) -> u64 {
    if moved != 0 {
        return if jit_vec_push_tmp_len(ctx, handle) != 0 { handle } else { 0 };
    }
    let ctx = unsafe { &mut *ctx };
    sync_vec_len(ctx, handle as usize);
    let idx = handle as usize;
    let Some(vector) = ctx.vecs.get(idx) else {
        ctx.fault = FAULT_INVALID_VALUE;
        return 0;
    };
    let len = ctx.vec_headers[idx].len as usize;
    let slots = vector.elem_slots;
    let elem_shape_id = vector.elem_shape_id;
    let max_len = vector.max_len;
    let Some(capacity) = grown_capacity(vector.capacity, len + 1, max_len) else {
        ctx.fault = FAULT_INVALID_VALUE;
        return 0;
    };
    let Some(words) = (len + 1).checked_mul(slots) else {
        ctx.fault = FAULT_MEMORY;
        return 0;
    };
    let Some(mut data) = try_alloc_words(ctx, words) else {
        return 0;
    };
    data.extend_from_slice(ctx.vecs[idx].data.as_slice());
    if elem_shape_id == u32::MAX {
        data.extend_from_slice(&ctx.vec_tmp[..slots]);
    } else {
        let new_elem = SavedSlots::copy_from(&ctx.vec_tmp[..slots]);
        if clone_children(ctx, &mut data, slots, elem_shape_id).is_none() {
            return 0;
        }
        data.extend_from_slice(new_elem.as_slice());
    }
    push_vec(
        ctx,
        JitVec {
            elem_slots: slots,
            elem_shape_id,
            max_len,
            capacity,
            data: VecStorage::Owned(data),
        },
    )
}

/// Fast path for 1-slot element `WithIndex`.
pub(super) extern "C" fn jit_vec_set1(
    ctx: *mut JitContext,
    handle: u64,
    index_raw: u64,
    is_signed: u8,
    val: u64,
    moved: u8,
) -> u64 {
    let ctx = unsafe { &mut *ctx };
    sync_vec_len(ctx, handle as usize);
    let Some(pos) = parse_index(ctx, index_raw, is_signed) else {
        return 0;
    };
    let idx = handle as usize;
    let Some((len, elem_shape_id, max_len, cap)) =
        ctx.vecs.get(idx).map(|v| (v.data.len(), v.elem_shape_id, v.max_len, v.capacity))
    else {
        ctx.fault = FAULT_INVALID_VALUE;
        return 0;
    };
    if pos >= len {
        ctx.fault = FAULT_INVALID_VALUE;
        return 0;
    }
    if moved != 0 {
        if !ensure_owned(ctx, idx, 0) {
            return 0;
        }
        let Some(buf) = ctx.vecs[idx].data.as_owned_mut() else {
            ctx.fault = FAULT_INVALID_VALUE;
            return 0;
        };
        buf[pos] = val;
        handle
    } else {
        let words = ctx.vecs[idx].data.len();
        let Some(mut data) = try_alloc_words(ctx, words) else { return 0; };
        data.extend_from_slice(ctx.vecs[idx].data.as_slice());
        if elem_shape_id != u32::MAX {
            if clone_children(ctx, &mut data[..pos], 1, elem_shape_id).is_none() {
                return 0;
            }
            if clone_children(ctx, &mut data[pos + 1..], 1, elem_shape_id).is_none() {
                return 0;
            }
        }
        data[pos] = val;
        push_vec(
            ctx,
            JitVec {
                elem_slots: 1,
                elem_shape_id,
                max_len,
                capacity: cap,
                data: VecStorage::Owned(data),
            },
        )
    }
}

/// Generic multi-slot `WithIndex` reading element slots from `ctx.vec_tmp[..elem_slots]`.
pub(super) extern "C" fn jit_vec_set_tmp(
    ctx: *mut JitContext,
    handle: u64,
    index_raw: u64,
    is_signed: u8,
    moved: u8,
) -> u64 {
    let ctx = unsafe { &mut *ctx };
    sync_vec_len(ctx, handle as usize);
    let Some(pos) = parse_index(ctx, index_raw, is_signed) else {
        return 0;
    };
    let idx = handle as usize;
    let Some((len, elem_shape_id, max_len, slots, cap)) =
        ctx.vecs.get(idx).map(|v| (v.len(), v.elem_shape_id, v.max_len, v.elem_slots, v.capacity))
    else {
        ctx.fault = FAULT_INVALID_VALUE;
        return 0;
    };
    if pos >= len {
        ctx.fault = FAULT_INVALID_VALUE;
        return 0;
    }
    let start = pos * slots;
    if moved != 0 {
        let saved = if ctx.vecs[idx].data.is_shared() {
            Some(SavedSlots::copy_from(&ctx.vec_tmp[..slots]))
        } else {
            None
        };
        if !ensure_owned(ctx, idx, 0) {
            return 0;
        }
        let src: &[u64] = match &saved {
            Some(s) => s.as_slice(),
            None => &ctx.vec_tmp[..slots],
        };
        let Some(buf) = ctx.vecs[idx].data.as_owned_mut() else {
            ctx.fault = FAULT_INVALID_VALUE;
            return 0;
        };
        buf[start..start + slots].copy_from_slice(src);
        handle
    } else {
        let words = ctx.vecs[idx].data.len();
        let Some(mut data) = try_alloc_words(ctx, words) else { return 0; };
        data.extend_from_slice(ctx.vecs[idx].data.as_slice());
        if elem_shape_id == u32::MAX {
            data[start..start + slots].copy_from_slice(&ctx.vec_tmp[..slots]);
        } else {
            let new_elem = SavedSlots::copy_from(&ctx.vec_tmp[..slots]);
            if clone_children(ctx, &mut data[..start], slots, elem_shape_id).is_none() {
                return 0;
            }
            if clone_children(ctx, &mut data[start + slots..], slots, elem_shape_id).is_none() {
                return 0;
            }
            data[start..start + slots].copy_from_slice(new_elem.as_slice());
        }
        push_vec(
            ctx,
            JitVec {
                elem_slots: slots,
                elem_shape_id,
                max_len,
                capacity: cap,
                data: VecStorage::Owned(data),
            },
        )
    }
}

/// Fast path for 1-slot element `VecInsert`.
pub(super) extern "C" fn jit_vec_insert1(
    ctx: *mut JitContext,
    handle: u64,
    index_raw: u64,
    is_signed: u8,
    val: u64,
    moved: u8,
) -> u64 {
    let ctx = unsafe { &mut *ctx };
    sync_vec_len(ctx, handle as usize);
    let Some(pos) = parse_index(ctx, index_raw, is_signed) else {
        return 0;
    };
    let idx = handle as usize;
    let Some((len, elem_shape_id, max_len, cap)) =
        ctx.vecs.get(idx).map(|v| (v.data.len(), v.elem_shape_id, v.max_len, v.capacity))
    else {
        ctx.fault = FAULT_INVALID_VALUE;
        return 0;
    };
    if pos > len {
        ctx.fault = FAULT_INVALID_VALUE;
        return 0;
    }
    let Some(new_logical_cap) = grown_capacity(cap, len + 1, max_len) else {
        ctx.fault = FAULT_INVALID_VALUE;
        return 0;
    };
    if moved != 0 {
        if !try_reserve_extra(ctx, idx, 1) { return 0; }
        let Some(buf) = ctx.vecs[idx].data.as_owned_mut() else {
            ctx.fault = FAULT_INVALID_VALUE;
            return 0;
        };
        buf.insert(pos, val);
        ctx.vecs[idx].capacity = new_logical_cap;
        sync_vec_header(ctx, idx);
        handle
    } else {
        let Some(mut data) = try_alloc_words(ctx, len + 1) else { return 0; };
        let src = ctx.vecs[idx].data.as_slice();
        data.extend_from_slice(&src[..pos]);
        data.push(val);
        data.extend_from_slice(&src[pos..]);
        if elem_shape_id != u32::MAX {
            if clone_children(ctx, &mut data[..pos], 1, elem_shape_id).is_none() {
                return 0;
            }
            if clone_children(ctx, &mut data[pos + 1..], 1, elem_shape_id).is_none() {
                return 0;
            }
        }
        push_vec(
            ctx,
            JitVec {
                elem_slots: 1,
                elem_shape_id,
                max_len,
                capacity: new_logical_cap,
                data: VecStorage::Owned(data),
            },
        )
    }
}

/// Generic multi-slot `VecInsert` reading element slots from `ctx.vec_tmp[..elem_slots]`.
pub(super) extern "C" fn jit_vec_insert_tmp(
    ctx: *mut JitContext,
    handle: u64,
    index_raw: u64,
    is_signed: u8,
    moved: u8,
) -> u64 {
    let ctx = unsafe { &mut *ctx };
    sync_vec_len(ctx, handle as usize);
    let Some(pos) = parse_index(ctx, index_raw, is_signed) else {
        return 0;
    };
    let idx = handle as usize;
    let Some((len, elem_shape_id, max_len, slots, cap)) =
        ctx.vecs.get(idx).map(|v| (v.len(), v.elem_shape_id, v.max_len, v.elem_slots, v.capacity))
    else {
        ctx.fault = FAULT_INVALID_VALUE;
        return 0;
    };
    if pos > len {
        ctx.fault = FAULT_INVALID_VALUE;
        return 0;
    }
    let Some(new_logical_cap) = grown_capacity(cap, len + 1, max_len) else {
        ctx.fault = FAULT_INVALID_VALUE;
        return 0;
    };
    let byte_pos = pos * slots;
    if moved != 0 {
        let saved = if ctx.vecs[idx].data.is_shared() {
            Some(SavedSlots::copy_from(&ctx.vec_tmp[..slots]))
        } else {
            None
        };
        if !try_reserve_extra(ctx, idx, slots) { return 0; }
        let src: &[u64] = match &saved {
            Some(s) => s.as_slice(),
            None => &ctx.vec_tmp[..slots],
        };
        let Some(buf) = ctx.vecs[idx].data.as_owned_mut() else {
            ctx.fault = FAULT_INVALID_VALUE;
            return 0;
        };
        buf.splice(byte_pos..byte_pos, src.iter().copied());
        ctx.vecs[idx].capacity = new_logical_cap;
        sync_vec_header(ctx, idx);
        handle
    } else {
        let Some(words) = (len + 1).checked_mul(slots) else { ctx.fault = FAULT_MEMORY; return 0; };
        let Some(mut data) = try_alloc_words(ctx, words) else { return 0; };
        let src = ctx.vecs[idx].data.as_slice();
        data.extend_from_slice(&src[..byte_pos]);
        data.extend_from_slice(&ctx.vec_tmp[..slots]);
        data.extend_from_slice(&src[byte_pos..]);
        if elem_shape_id != u32::MAX {
            if clone_children(ctx, &mut data[..byte_pos], slots, elem_shape_id).is_none() {
                return 0;
            }
            if clone_children(ctx, &mut data[byte_pos + slots..], slots, elem_shape_id).is_none() {
                return 0;
            }
        }
        push_vec(
            ctx,
            JitVec {
                elem_slots: slots,
                elem_shape_id,
                max_len,
                capacity: new_logical_cap,
                data: VecStorage::Owned(data),
            },
        )
    }
}

pub(super) extern "C" fn jit_vec_eq(ctx: *mut JitContext, left: u64, right: u64) -> u8 {
    let ctx = unsafe { &mut *ctx };
    sync_vec_len(ctx, left as usize);
    sync_vec_len(ctx, right as usize);
    match (ctx.vecs.get(left as usize), ctx.vecs.get(right as usize)) {
        (Some(a), Some(b)) => u8::from(a.elem_slots == b.elem_slots && a.data.as_slice() == b.data.as_slice()),
        _ => 0,
    }
}

pub(super) extern "C" fn jit_vec_slice(
    ctx: *mut JitContext,
    handle: u64,
    start_raw: u64,
    start_signed: u8,
    end_raw: u64,
    end_signed: u8,
    shape_id: u32,
) -> u64 {
    let ctx = unsafe { &mut *ctx };
    let idx = handle as usize;
    sync_vec_len(ctx, idx);
    if ctx.fault != FAULT_NONE {
        return 0;
    }
    let (Some(start), Some(end)) = (
        parse_index(ctx, start_raw, start_signed),
        parse_index(ctx, end_raw, end_signed),
    ) else {
        return 0;
    };
    let Some((elem_slots, max_len, len)) =
        ctx.vecs.get(idx).map(|v| (v.elem_slots, v.max_len, v.len()))
    else {
        ctx.fault = FAULT_INVALID_VALUE;
        return 0;
    };
    if start > end || end > len {
        ctx.fault = FAULT_INVALID_VALUE;
        return 0;
    }
    let slice_len = end - start;
    if slice_len == 0 {
        return push_vec(
            ctx,
            JitVec {
                elem_slots,
                elem_shape_id: shape_id,
                max_len,
                capacity: 0,
                data: VecStorage::Owned(ArenaVec::new_in(Arena)),
            },
        );
    }
    if !check_mem(ctx, SLICE_VIEW_OVERHEAD_BYTES) {
        return 0;
    }
    let (buf, base_start) = match &mut ctx.vecs[idx].data {
        VecStorage::Shared { buf, start: s, .. } => (Arc::clone(buf), *s),
        slot @ VecStorage::Owned(_) => {
            let taken = match std::mem::replace(slot, VecStorage::Owned(ArenaVec::new_in(Arena))) {
                VecStorage::Owned(v) => v,
                VecStorage::Shared { .. } => {
                    ctx.fault = FAULT_INVALID_VALUE;
                    return 0;
                }
            };
            let full_end = taken.len();
            let rc = Arc::new(taken);
            *slot = VecStorage::Shared {
                buf: Arc::clone(&rc),
                start: 0,
                end: full_end,
            };
            sync_vec_header(ctx, idx);
            (rc, 0)
        }
    };
    let slice_start = base_start + start * elem_slots;
    let slice_end = base_start + end * elem_slots;
    push_vec(
        ctx,
        JitVec {
            elem_slots,
            elem_shape_id: shape_id,
            max_len,
            capacity: slice_len,
            data: VecStorage::Shared {
                buf,
                start: slice_start,
                end: slice_end,
            },
        },
    )
}

pub(super) extern "C" fn jit_vec_from(
    ctx: *mut JitContext,
    handle: u64,
    max_len: u64,
    shape_id: u32,
) -> u64 {
    let ctx = unsafe { &mut *ctx };
    sync_vec_len(ctx, handle as usize);
    let Some(src) = ctx.vecs.get(handle as usize) else {
        ctx.fault = FAULT_INVALID_VALUE;
        return 0;
    };
    let elem_slots = src.elem_slots;
    let count = src.len();
    if count > max_len as usize {
        ctx.fault = FAULT_INVALID_VALUE;
        return 0;
    }
    let Some(data) = copy_elements(ctx, handle as usize, 0..count * elem_slots, shape_id) else {
        return 0;
    };
    push_vec(
        ctx,
        JitVec {
            elem_slots,
            elem_shape_id: shape_id,
            max_len: max_len as usize,
            capacity: count,
            data: VecStorage::Owned(data),
        },
    )
}

pub(super) extern "C" fn jit_vec_clear(ctx: *mut JitContext, handle: u64, moved: u8, reset_capacity: u8) -> u64 {
    let ctx = unsafe { &mut *ctx };
    sync_vec_len(ctx, handle as usize);
    let idx = handle as usize;
    let Some((elem_slots, elem_shape_id, max_len, cap)) =
        ctx.vecs.get(idx).map(|v| (v.elem_slots, v.elem_shape_id, v.max_len, v.capacity))
    else {
        ctx.fault = FAULT_INVALID_VALUE;
        return 0;
    };
    if moved != 0 {
        match &mut ctx.vecs[idx].data {
            VecStorage::Owned(buf) => buf.clear(),
            slot @ VecStorage::Shared { .. } => {
                *slot = VecStorage::Owned(ArenaVec::new_in(Arena));
            }
        }
        if reset_capacity != 0 { ctx.vecs[idx].capacity = 0; }
        sync_vec_header(ctx, idx);
        handle
    } else {
        let new_cap = if reset_capacity != 0 { 0 } else { cap };
        push_vec(
            ctx,
            JitVec {
                elem_slots,
                elem_shape_id,
                max_len,
                capacity: new_cap,
                data: VecStorage::Owned(ArenaVec::new_in(Arena)),
            },
        )
    }
}

pub(super) extern "C" fn jit_vec_reserve(
    ctx: *mut JitContext,
    handle: u64,
    add_raw: u64,
    is_signed: u8,
    moved: u8,
) -> u64 {
    let ctx = unsafe { &mut *ctx };
    sync_vec_len(ctx, handle as usize);
    let Some(additional) = parse_index(ctx, add_raw, is_signed) else {
        return 0;
    };
    let idx = handle as usize;
    let Some((len, elem_shape_id, max_len, slots, cap)) =
        ctx.vecs.get(idx).map(|v| (v.len(), v.elem_shape_id, v.max_len, v.elem_slots, v.capacity))
    else {
        ctx.fault = FAULT_INVALID_VALUE;
        return 0;
    };
    let Some(needed) = len.checked_add(additional) else {
        ctx.fault = FAULT_INVALID_VALUE;
        return 0;
    };
    let Some(new_logical_cap) = grown_capacity(cap, needed, max_len) else {
        ctx.fault = FAULT_INVALID_VALUE;
        return 0;
    };
    if moved != 0 {
        let Some(extra_words) = additional.checked_mul(slots) else {
            ctx.fault = FAULT_MEMORY;
            return 0;
        };
        if !try_reserve_extra(ctx, idx, extra_words) {
            return 0;
        }
        ctx.vecs[idx].capacity = new_logical_cap;
        sync_vec_header(ctx, idx);
        handle
    } else {
        let Some(words) = needed.checked_mul(slots) else {
            ctx.fault = FAULT_MEMORY;
            return 0;
        };
        let Some(mut data) = try_alloc_words(ctx, words) else {
            return 0;
        };
        data.extend_from_slice(ctx.vecs[idx].data.as_slice());
        if clone_children(ctx, &mut data, slots, elem_shape_id).is_none() {
            return 0;
        }
        push_vec(
            ctx,
            JitVec {
                elem_slots: slots,
                elem_shape_id,
                max_len,
                capacity: new_logical_cap,
                data: VecStorage::Owned(data),
            },
        )
    }
}

pub(super) extern "C" fn jit_vec_extend(
    ctx: *mut JitContext,
    handle: u64,
    other: u64,
    moved: u8,
    shape_id: u32,
) -> u64 {
    let ctx = unsafe { &mut *ctx };
    let (idx, oidx) = (handle as usize, other as usize);
    sync_vec_len(ctx, idx);
    sync_vec_len(ctx, oidx);
    let (Some((len, max_len, slots, cap)), Some(olen)) = (
        ctx.vecs.get(idx).map(|v| (v.len(), v.max_len, v.elem_slots, v.capacity)),
        ctx.vecs.get(oidx).map(JitVec::len),
    ) else {
        ctx.fault = FAULT_INVALID_VALUE;
        return 0;
    };
    let Some(total) = len.checked_add(olen) else {
        ctx.fault = FAULT_INVALID_VALUE;
        return 0;
    };
    let Some(new_logical_cap) = grown_capacity(cap, total, max_len) else {
        ctx.fault = FAULT_INVALID_VALUE;
        return 0;
    };
    if moved != 0 {
        let Some(extra_words) = olen.checked_mul(slots) else {
            ctx.fault = FAULT_MEMORY;
            return 0;
        };
        if !try_reserve_extra(ctx, idx, extra_words) {
            return 0;
        }
        if shape_id == u32::MAX {
            if idx == oidx {
                let Some(buf) = ctx.vecs[idx].data.as_owned_mut() else {
                    ctx.fault = FAULT_INVALID_VALUE;
                    return 0;
                };
                buf.extend_from_within(..extra_words);
            } else {
                let Ok([dest, source]) = ctx.vecs.get_disjoint_mut([idx, oidx]) else {
                    ctx.fault = FAULT_INVALID_VALUE;
                    return 0;
                };
                let Some(dest_buf) = dest.data.as_owned_mut() else {
                    ctx.fault = FAULT_INVALID_VALUE;
                    return 0;
                };
                dest_buf.extend_from_slice(&source.data.as_slice()[..extra_words]);
            }
        } else {
            let Some(mut extra) = copy_elements(ctx, oidx, 0..extra_words, shape_id) else {
                return 0;
            };
            let Some(dest_buf) = ctx.vecs[idx].data.as_owned_mut() else {
                ctx.fault = FAULT_INVALID_VALUE;
                return 0;
            };
            dest_buf.extend_from_slice(&extra);
            ctx.heap_bytes = ctx.heap_bytes.saturating_sub(extra_words.saturating_mul(8));
            if ctx.recycled_vec.is_none() && extra.capacity() <= 256 {
                extra.clear();
                ctx.recycled_vec = Some(extra);
            }
        }
        ctx.vecs[idx].capacity = new_logical_cap;
        sync_vec_header(ctx, idx);
        handle
    } else {
        let Some(words) = total.checked_mul(slots) else {
            ctx.fault = FAULT_MEMORY;
            return 0;
        };
        let Some(mut data) = try_alloc_words(ctx, words) else {
            return 0;
        };
        data.extend_from_slice(ctx.vecs[idx].data.as_slice());
        data.extend_from_slice(ctx.vecs[oidx].data.as_slice());
        if clone_children(ctx, &mut data, slots, shape_id).is_none() {
            return 0;
        }
        push_vec(
            ctx,
            JitVec {
                elem_slots: slots,
                elem_shape_id: shape_id,
                max_len,
                capacity: new_logical_cap,
                data: VecStorage::Owned(data),
            },
        )
    }
}

pub(super) extern "C" fn jit_vec_truncate(
    ctx: *mut JitContext,
    handle: u64,
    len_raw: u64,
    is_signed: u8,
    moved: u8,
) -> u64 {
    let ctx = unsafe { &mut *ctx };
    sync_vec_len(ctx, handle as usize);
    let Some(new_len) = parse_index(ctx, len_raw, is_signed) else {
        return 0;
    };
    let idx = handle as usize;
    let Some((slots, elem_shape_id, max_len, cap)) =
        ctx.vecs.get(idx).map(|v| (v.elem_slots, v.elem_shape_id, v.max_len, v.capacity))
    else {
        ctx.fault = FAULT_INVALID_VALUE;
        return 0;
    };
    let keep = new_len.saturating_mul(slots);
    if moved != 0 {
        match &mut ctx.vecs[idx].data {
            VecStorage::Owned(buf) => buf.truncate(keep),
            VecStorage::Shared { start, end, .. } => {
                *end = start.saturating_add(keep).min(*end);
            }
        }
        sync_vec_header(ctx, idx);
        handle
    } else {
        let actual = keep.min(ctx.vecs[idx].data.len());
        let Some(data) = copy_elements(ctx, idx, 0..actual, elem_shape_id) else { return 0; };
        push_vec(
            ctx,
            JitVec {
                elem_slots: slots,
                elem_shape_id,
                max_len,
                capacity: cap,
                data: VecStorage::Owned(data),
            },
        )
    }
}

pub(super) extern "C" fn jit_vec_reverse(ctx: *mut JitContext, handle: u64, moved: u8) -> u64 {
    let ctx = unsafe { &mut *ctx };
    sync_vec_len(ctx, handle as usize);
    let idx = handle as usize;
    let Some((slots, elem_shape_id, max_len, cap)) =
        ctx.vecs.get(idx).map(|v| (v.elem_slots, v.elem_shape_id, v.max_len, v.capacity))
    else {
        ctx.fault = FAULT_INVALID_VALUE;
        return 0;
    };
    let rev = |data: &mut [u64]| {
        if slots == 1 {
            data.reverse();
        } else {
            let count = data.len() / slots;
            for i in 0..count / 2 {
                let a = i * slots;
                let b = (count - 1 - i) * slots;
                for s in 0..slots {
                    data.swap(a + s, b + s);
                }
            }
        }
    };
    if moved != 0 {
        if !ensure_owned(ctx, idx, 0) {
            return 0;
        }
        let Some(buf) = ctx.vecs[idx].data.as_owned_mut() else {
            ctx.fault = FAULT_INVALID_VALUE;
            return 0;
        };
        rev(buf);
        handle
    } else {
        let words = ctx.vecs[idx].data.len();
        let Some(mut data) = copy_elements(ctx, idx, 0..words, elem_shape_id) else { return 0; };
        rev(&mut data);
        push_vec(
            ctx,
            JitVec {
                elem_slots: slots,
                elem_shape_id,
                max_len,
                capacity: cap,
                data: VecStorage::Owned(data),
            },
        )
    }
}

pub(super) extern "C" fn jit_vec_swap(
    ctx: *mut JitContext,
    handle: u64,
    l_raw: u64,
    l_signed: u8,
    r_raw: u64,
    r_signed: u8,
    moved: u8,
) -> u64 {
    let ctx = unsafe { &mut *ctx };
    sync_vec_len(ctx, handle as usize);
    let (Some(l), Some(r)) = (parse_index(ctx, l_raw, l_signed), parse_index(ctx, r_raw, r_signed)) else {
        return 0;
    };
    let idx = handle as usize;
    let Some((len, slots, elem_shape_id, max_len, cap)) =
        ctx.vecs.get(idx).map(|v| (v.len(), v.elem_slots, v.elem_shape_id, v.max_len, v.capacity))
    else {
        ctx.fault = FAULT_INVALID_VALUE;
        return 0;
    };
    if l >= len || r >= len {
        ctx.fault = FAULT_INVALID_VALUE;
        return 0;
    }
    let do_swap = |data: &mut [u64]| {
        if l != r {
            for s in 0..slots {
                data.swap(l * slots + s, r * slots + s);
            }
        }
    };
    if moved != 0 {
        if l != r {
            if !ensure_owned(ctx, idx, 0) {
                return 0;
            }
            let Some(buf) = ctx.vecs[idx].data.as_owned_mut() else {
                ctx.fault = FAULT_INVALID_VALUE;
                return 0;
            };
            do_swap(buf);
        }
        handle
    } else {
        let words = ctx.vecs[idx].data.len();
        let Some(mut data) = copy_elements(ctx, idx, 0..words, elem_shape_id) else { return 0; };
        do_swap(&mut data);
        push_vec(
            ctx,
            JitVec {
                elem_slots: slots,
                elem_shape_id,
                max_len,
                capacity: cap,
                data: VecStorage::Owned(data),
            },
        )
    }
}

/// Pops last element into `ctx.vec_tmp[..elem_slots]`, sets `ctx.wide_tmp[0] = 1`
/// (Some) or `0` (None), and returns the updated vector handle.
pub(super) extern "C" fn jit_vec_pop(ctx: *mut JitContext, handle: u64, moved: u8) -> u64 {
    let ctx = unsafe { &mut *ctx };
    sync_vec_len(ctx, handle as usize);
    let idx = handle as usize;
    if moved != 0 {
        if let Some(vector) = ctx.vecs.get_mut(idx) {
            if vector.elem_slots == 1 {
                if let VecStorage::Owned(buf) = &mut vector.data {
                    if let Some(val) = buf.pop() {
                        ctx.vec_tmp[0] = val;
                        ctx.wide_tmp[0] = 1;
                        ctx.vec_headers[idx].len = buf.len() as u32;
                    } else {
                        ctx.wide_tmp[0] = 0;
                    }
                    return handle;
                }
            }
        }
    }
    let Some((len, slots, elem_shape_id, max_len, cap)) =
        ctx.vecs.get(idx).map(|v| (v.len(), v.elem_slots, v.elem_shape_id, v.max_len, v.capacity))
    else {
        ctx.fault = FAULT_INVALID_VALUE;
        return 0;
    };
    if len == 0 {
        ctx.wide_tmp[0] = 0;
        if moved != 0 {
            return handle;
        }
        return push_vec(
            ctx,
            JitVec {
                elem_slots: slots,
                elem_shape_id,
                max_len,
                capacity: cap,
                data: VecStorage::Owned(ArenaVec::new_in(Arena)),
            },
        );
    }
    let keep = (len - 1) * slots;
    if moved != 0 {
        if ctx.vecs[idx].data.is_shared() {
            let mut popped = SavedSlots::copy_from(&ctx.vecs[idx].data.as_slice()[keep..keep + slots]);
            if elem_shape_id != u32::MAX && !super::deep_clone_by_id(ctx, elem_shape_id, popped.as_mut_slice()) {
                return 0;
            }
            if let VecStorage::Shared { end, .. } = &mut ctx.vecs[idx].data {
                *end -= slots;
            }
            ctx.vec_tmp[..slots].copy_from_slice(popped.as_slice());
            ctx.wide_tmp[0] = 1;
            sync_vec_header(ctx, idx);
            return handle;
        }
        let Some(buf) = ctx.vecs[idx].data.as_owned_mut() else {
            ctx.fault = FAULT_INVALID_VALUE;
            return 0;
        };
        ctx.vec_tmp[..slots].copy_from_slice(&buf[keep..keep + slots]);
        ctx.wide_tmp[0] = 1;
        buf.truncate(keep);
        sync_vec_header(ctx, idx);
        handle
    } else {
        let Some(data) = copy_elements(ctx, idx, 0..keep, elem_shape_id) else { return 0; };
        let mut popped = SavedSlots::copy_from(&ctx.vecs[idx].data.as_slice()[keep..keep + slots]);
        if !super::deep_clone_by_id(ctx, elem_shape_id, popped.as_mut_slice()) {
            return 0;
        }
        ctx.vec_tmp[..slots].copy_from_slice(popped.as_slice());
        ctx.wide_tmp[0] = 1;
        push_vec(
            ctx,
            JitVec {
                elem_slots: slots,
                elem_shape_id,
                max_len,
                capacity: cap,
                data: VecStorage::Owned(data),
            },
        )
    }
}

/// Removes element at `index` into `ctx.vec_tmp[..elem_slots]` and returns updated handle.
pub(super) extern "C" fn jit_vec_remove(
    ctx: *mut JitContext,
    handle: u64,
    index_raw: u64,
    is_signed: u8,
    moved: u8,
) -> u64 {
    let ctx = unsafe { &mut *ctx };
    sync_vec_len(ctx, handle as usize);
    let Some(pos) = parse_index(ctx, index_raw, is_signed) else {
        return 0;
    };
    let idx = handle as usize;
    let Some((len, slots, elem_shape_id, max_len, cap)) =
        ctx.vecs.get(idx).map(|v| (v.len(), v.elem_slots, v.elem_shape_id, v.max_len, v.capacity))
    else {
        ctx.fault = FAULT_INVALID_VALUE;
        return 0;
    };
    if pos >= len {
        ctx.fault = FAULT_INVALID_VALUE;
        return 0;
    }
    let start = pos * slots;
    if moved != 0 {
        if (pos == 0 || pos + 1 == len)
            && matches!(ctx.vecs[idx].data, VecStorage::Shared { .. })
        {
            let mut removed =
                SavedSlots::copy_from(&ctx.vecs[idx].data.as_slice()[start..start + slots]);
            if !super::deep_clone_by_id(ctx, elem_shape_id, removed.as_mut_slice()) {
                return 0;
            }
            ctx.vec_tmp[..slots].copy_from_slice(removed.as_slice());
            if let VecStorage::Shared {
                start: s, end: e, ..
            } = &mut ctx.vecs[idx].data
            {
                if pos == 0 {
                    *s += slots;
                } else {
                    *e -= slots;
                }
            }
            sync_vec_header(ctx, idx);
            return handle;
        }
        if !ensure_owned(ctx, idx, 0) {
            return 0;
        }
        let Some(buf) = ctx.vecs[idx].data.as_owned_mut() else {
            ctx.fault = FAULT_INVALID_VALUE;
            return 0;
        };
        ctx.vec_tmp[..slots].copy_from_slice(&buf[start..start + slots]);
        if pos + 1 == len {
            buf.truncate(start);
        } else {
            buf.drain(start..start + slots);
        }
        sync_vec_header(ctx, idx);
        handle
    } else {
        let Some(mut data) = try_alloc_words(ctx, (len - 1) * slots) else { return 0; };
        let src = ctx.vecs[idx].data.as_slice();
        data.extend_from_slice(&src[..start]);
        data.extend_from_slice(&src[start + slots..]);
        if clone_children(ctx, &mut data, slots, elem_shape_id).is_none() {
            return 0;
        }
        let mut removed = SavedSlots::copy_from(&ctx.vecs[idx].data.as_slice()[start..start + slots]);
        if !super::deep_clone_by_id(ctx, elem_shape_id, removed.as_mut_slice()) {
            return 0;
        }
        ctx.vec_tmp[..slots].copy_from_slice(removed.as_slice());
        push_vec(
            ctx,
            JitVec {
                elem_slots: slots,
                elem_shape_id,
                max_len,
                capacity: cap,
                data: VecStorage::Owned(data),
            },
        )
    }
}

const MAX_POOLED_VECS: usize = 4096;

type VecPoolBufs = (Vec<JitVec>, Vec<JitVecHeader>, Option<ArenaVec<u64>>);

thread_local! {
    static VEC_POOL: std::cell::RefCell<Option<VecPoolBufs>> =
        const { std::cell::RefCell::new(None) };
}

pub(super) fn take_pooled_vecs() -> VecPoolBufs {
    VEC_POOL.with(|cell| {
        if let Some(mut bufs) = cell.borrow_mut().take() {
            bufs.0.clear();
            bufs.1.clear();
            bufs
        } else {
            (Vec::new(), Vec::new(), None)
        }
    })
}

pub(super) fn recycle_vecs(
    vecs: &mut Vec<JitVec>,
    headers: &mut Vec<JitVecHeader>,
    recycled: &mut Option<ArenaVec<u64>>,
) {
    let mut spare = recycled.take();
    if spare.is_none() {
        for v in vecs.drain(..) {
            if let VecStorage::Owned(mut d) = v.data {
                if d.capacity() > 0 && d.capacity() <= 256 {
                    d.clear();
                    spare = Some(d);
                    break;
                }
            }
        }
    }
    vecs.clear();
    headers.clear();
    if vecs.capacity() == 0 && spare.is_none() {
        return;
    }
    if vecs.capacity() > MAX_POOLED_VECS {
        return;
    }
    let taken_v = std::mem::take(vecs);
    let taken_h = std::mem::take(headers);
    let _ = VEC_POOL.try_with(|cell| {
        let mut slot = cell.borrow_mut();
        if slot.as_ref().is_none_or(|b| b.0.capacity() < taken_v.capacity() || (b.2.is_none() && spare.is_some())) {
            *slot = Some((taken_v, taken_h, spare));
        }
    });
}

#[cfg(test)]
mod slice_cow_tests {
    use super::*;

    #[test]
    fn vec_storage_shared_view_offsets_and_fast_cap() {
        let mut buf = ArenaVec::new_in(Arena);
        buf.extend_from_slice(&[0u64, 10, 20, 30, 40, 50, 60, 70, 80, 90]);
        let orig_ptr = buf.as_ptr();
        let owned = JitVec {
            elem_slots: 1,
            elem_shape_id: u32::MAX,
            max_len: 64,
            capacity: 16,
            data: VecStorage::Owned(buf),
        };
        assert!(fast_cap(&owned) >= 10);
        assert!(!owned.data.is_shared());

        let rc = Arc::new(match owned.data {
            VecStorage::Owned(v) => v,
            VecStorage::Shared { .. } => unreachable!(),
        });
        let parent = JitVec {
            elem_slots: 1,
            elem_shape_id: u32::MAX,
            max_len: 64,
            capacity: 16,
            data: VecStorage::Shared { buf: Arc::clone(&rc), start: 0, end: 10 },
        };
        let slice1 = JitVec {
            elem_slots: 1,
            elem_shape_id: u32::MAX,
            max_len: 64,
            capacity: 6,
            data: VecStorage::Shared { buf: Arc::clone(&rc), start: 2, end: 8 },
        };
        let slice2 = JitVec {
            elem_slots: 1,
            elem_shape_id: u32::MAX,
            max_len: 64,
            capacity: 4,
            data: VecStorage::Shared { buf: Arc::clone(&rc), start: 3, end: 7 },
        };

        assert_eq!(fast_cap(&parent), 0);
        assert_eq!(fast_cap(&slice1), 0);
        assert_eq!(fast_cap(&slice2), 0);
        assert_eq!(slice1.data.owned_capacity(), 0);
        assert_eq!(slice1.data.as_ptr(), unsafe { orig_ptr.add(2) });
        assert_eq!(slice2.data.as_ptr(), unsafe { orig_ptr.add(3) });
        assert_eq!(slice1.data.as_slice(), &[20, 30, 40, 50, 60, 70]);
        assert_eq!(slice2.data.as_slice(), &[30, 40, 50, 60]);
    }

    #[test]
    fn vec_storage_shared_clone_write_detach_preserves_original_and_reuses_capacity() {
        crate::cranelift_jit::with_test_ctx(|ctx| {
            let ctx_ptr: *mut JitContext<'_> = ctx;
            let orig_h = jit_vec_new(ctx_ptr, 1, 128, 32, 0, u32::MAX);
            for i in 0u64..32 {
                assert_ne!(jit_vec_push1(ctx_ptr, orig_h, i, 1), u64::MAX);
            }
            let cloned_h = jit_vec_clone(ctx_ptr, orig_h);
            assert_ne!(cloned_h, u64::MAX);
            assert_eq!(ctx.fault, crate::cranelift_jit::FAULT_NONE);

            let orig_idx = orig_h as usize;
            let cloned_idx = cloned_h as usize;
            assert!(ctx.vecs[orig_idx].data.is_shared());
            assert!(ctx.vecs[cloned_idx].data.is_shared());
            assert!(ctx.vecs[cloned_idx].data.as_owned_mut().is_none());
            assert_eq!(ctx.vecs[orig_idx].data.as_ptr(), ctx.vecs[cloned_idx].data.as_ptr());
            assert_eq!(fast_cap(&ctx.vecs[orig_idx]), 0);
            assert_eq!(fast_cap(&ctx.vecs[cloned_idx]), 0);

            // Real JIT write + push must trigger CoW detach on cloned without touching orig.
            let ctx_ptr: *mut JitContext<'_> = ctx;
            assert_ne!(jit_vec_set1(ctx_ptr, cloned_h, 5, 0, 9999, 1), u64::MAX);
            assert_eq!(ctx.fault, crate::cranelift_jit::FAULT_NONE);
            assert!(!ctx.vecs[cloned_idx].data.is_shared(), "jit_vec_set1 must detach shared vec");
            let cap_after_set = ctx.vecs[cloned_idx].data.owned_capacity();
            let ptr_after_set = ctx.vecs[cloned_idx].data.as_ptr();

            let ctx_ptr: *mut JitContext<'_> = ctx;
            assert_ne!(jit_vec_push1(ctx_ptr, cloned_h, 32, 1), u64::MAX);
            assert_eq!(ctx.fault, crate::cranelift_jit::FAULT_NONE);

            assert_eq!(ctx.vecs[orig_idx].data.len(), 32);
            assert_eq!(ctx.vecs[orig_idx].data.as_slice()[5], 5);
            assert_eq!(ctx.vecs[cloned_idx].data.len(), 33);
            assert_eq!(ctx.vecs[cloned_idx].data.as_slice()[5], 9999);
            assert_eq!(ctx.vecs[cloned_idx].data.as_slice()[32], 32);
            assert!(ctx.vecs[cloned_idx].data.owned_capacity() >= 33);
            assert!(fast_cap(&ctx.vecs[cloned_idx]) >= 33);
            assert_eq!(fast_cap(&ctx.vecs[orig_idx]), 0);
            if cap_after_set >= 33 {
                assert_eq!(ctx.vecs[cloned_idx].data.as_ptr(), ptr_after_set, "subsequent push should reuse detached capacity");
            }
        });
    }

    #[test]
    fn vec_pool_recycle_reuses_owned_buffer_capacity_cleanly() {
        let mut vecs = Vec::new();
        let mut headers = Vec::new();
        let mut recycled: Option<ArenaVec<u64>> = None;

        let mut buf = ArenaVec::new_in(Arena);
        buf.reserve_exact(64);
        buf.extend_from_slice(&[1, 2, 3, 4]);
        let ptr_before = buf.as_ptr();
        let cap_before = buf.capacity();
        vecs.push(JitVec {
            elem_slots: 1,
            elem_shape_id: u32::MAX,
            max_len: 256,
            capacity: 64,
            data: VecStorage::Owned(buf),
        });
        headers.push(JitVecHeader { ptr: ptr_before, len: 4, fast_cap: 64 });

        recycle_vecs(&mut vecs, &mut headers, &mut recycled);
        let (reused_vecs, reused_headers, reused_spare) = take_pooled_vecs();
        assert!(reused_vecs.is_empty());
        assert!(reused_headers.is_empty());
        let spare = reused_spare.expect("expected recycled ArenaVec buffer");
        assert!(spare.is_empty(), "recycled buffer must be cleared");
        assert!(spare.capacity() >= cap_before);
    }
}
