//! Managed `Vec<T>` arena runtime helpers for Tier 1 Cranelift JIT.
//!
//! Each `Vec<T>` is a `u64` index into `JitContext::vecs`, storing either:
//! - 8B-word element slots in `VecStorage::Owned(ArenaVec<u64>)` / `VecStorage::Shared`, or
//! - `1/2/4 B` packed scalar elements (`Vec<u8..f32>`, P0-2 `PackedScalar`) in 8B-aligned
//!   `VecStorage::PackedOwned` / `VecStorage::PackedShared`.
//! All buffers are dropped automatically when `JitContext` drops, enforcing
//! `sequence_capacity` and `max_memory_bytes` strictly by `elem_byte_stride`.

use super::arena::{Arena, ArenaVec};
use super::{JitContext, FAULT_INVALID_VALUE, FAULT_MEMORY, FAULT_NONE};
use std::ops::Range;
use std::sync::Arc;

pub(super) const SLICE_VIEW_OVERHEAD_BYTES: usize =
    std::mem::size_of::<JitVec>() + std::mem::size_of::<JitVecHeader>();

pub(super) const PACKED_STRIDE_SHIFT: u32 = 24;
pub(super) const PACKED_SIGNED_BIT: u32 = 1u32 << 28;

#[inline]
pub(super) fn decode_slots_arg(raw: u32) -> (usize, Option<(u8, bool)>) {
    let stride = ((raw >> PACKED_STRIDE_SHIFT) & 0xF) as u8;
    let signed = (raw & PACKED_SIGNED_BIT) != 0;
    let slots = (raw & 0x00FF_FFFF) as usize;
    if matches!(stride, 1 | 2 | 4) {
        (1, Some((stride, signed)))
    } else {
        (slots, None)
    }
}

#[inline]
pub(super) fn packed_words_for(elems: usize, stride: u8) -> Option<usize> {
    let bytes = elems.checked_mul(stride as usize)?;
    Some(bytes.div_ceil(8))
}

#[inline]
pub(super) unsafe fn read_packed_at(base: *const u8, idx: usize, stride: u8, signed: bool) -> u64 {
    unsafe {
        match (stride, signed) {
            (1, false) => u64::from(*base.add(idx)),
            (1, true) => (*base.add(idx) as i8 as i64) as u64,
            (2, false) => u64::from(*(base.add(idx * 2) as *const u16)),
            (2, true) => (*(base.add(idx * 2) as *const i16) as i64) as u64,
            (4, false) => u64::from(*(base.add(idx * 4) as *const u32)),
            (4, true) => (*(base.add(idx * 4) as *const i32) as i64) as u64,
            _ => 0,
        }
    }
}

#[inline]
pub(super) unsafe fn write_packed_at(base: *mut u8, idx: usize, stride: u8, val: u64) {
    unsafe {
        match stride {
            1 => *base.add(idx) = val as u8,
            2 => *(base.add(idx * 2) as *mut u16) = val as u16,
            4 => *(base.add(idx * 4) as *mut u32) = val as u32,
            _ => {}
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(super) struct VecHeader<T = u8> {
    pub ptr: *const T,
    pub len: u64,
}

/// Packed 16-byte vector header shared between Rust and Cranelift JIT fast paths.
/// `ptr` (+0) is the byte-aligned base pointer (`*const u64` for 8B*K words, or 1/2/4B-aligned
/// byte base cast to `*const u64` for `PackedScalar`), `len` (+8) is logical element count,
/// and `fast_cap` (+12) is exclusive in-place element capacity (`0` when shared).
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
    PackedOwned {
        buf: ArenaVec<u64>,
        elem_len: usize,
        stride: u8,
        signed: bool,
    },
    PackedShared {
        buf: Arc<ArenaVec<u64>>,
        start_elem: usize,
        end_elem: usize,
        stride: u8,
        signed: bool,
    },
}

impl VecStorage {
    #[inline]
    pub(super) fn is_packed(&self) -> bool {
        matches!(self, Self::PackedOwned { .. } | Self::PackedShared { .. })
    }

    #[inline]
    pub(super) fn packed_info(&self) -> Option<(u8, bool)> {
        match self {
            Self::PackedOwned { stride, signed, .. }
            | Self::PackedShared { stride, signed, .. } => Some((*stride, *signed)),
            _ => None,
        }
    }

    #[inline]
    pub(super) fn elem_byte_stride(&self, elem_slots: usize) -> usize {
        match self {
            Self::PackedOwned { stride, .. } | Self::PackedShared { stride, .. } => *stride as usize,
            _ => elem_slots * 8,
        }
    }

    /// Word length for 8B-word storage, or element length for `Packed*` (where `elem_slots == 1`).
    #[inline]
    pub(super) fn len(&self) -> usize {
        match self {
            Self::Owned(v) => v.len(),
            Self::Shared { start, end, .. } => end - start,
            Self::PackedOwned { elem_len, .. } => *elem_len,
            Self::PackedShared { start_elem, end_elem, .. } => end_elem - start_elem,
        }
    }

    #[inline]
    pub(super) fn as_ptr(&self) -> *const u64 {
        match self {
            Self::Owned(v) => v.as_ptr(),
            Self::Shared { buf, start, .. } => unsafe { buf.as_ptr().add(*start) },
            Self::PackedOwned { buf, .. } => buf.as_ptr(),
            Self::PackedShared { buf, start_elem, stride, .. } => unsafe {
                (buf.as_ptr() as *const u8).add(*start_elem * (*stride as usize)) as *const u64
            },
        }
    }

    #[inline]
    pub(super) fn as_byte_slice(&self, elem_len: usize) -> &[u8] {
        match self {
            Self::Owned(v) => unsafe {
                std::slice::from_raw_parts(v.as_ptr() as *const u8, v.len() * 8)
            },
            Self::Shared { buf, start, end } => unsafe {
                std::slice::from_raw_parts(buf.as_ptr().add(*start) as *const u8, (*end - *start) * 8)
            },
            Self::PackedOwned { buf, stride, .. } => unsafe {
                std::slice::from_raw_parts(buf.as_ptr() as *const u8, elem_len * (*stride as usize))
            },
            Self::PackedShared { buf, start_elem, stride, .. } => unsafe {
                let p = (buf.as_ptr() as *const u8).add(*start_elem * (*stride as usize));
                std::slice::from_raw_parts(p, elem_len * (*stride as usize))
            },
        }
    }

    #[inline]
    pub(super) fn read_packed_elem(&self, idx: usize) -> Option<u64> {
        match self {
            Self::PackedOwned { buf, elem_len, stride, signed } => {
                if idx >= *elem_len { return None; }
                Some(unsafe { read_packed_at(buf.as_ptr() as *const u8, idx, *stride, *signed) })
            }
            Self::PackedShared { buf, start_elem, end_elem, stride, signed } => {
                let len = end_elem.saturating_sub(*start_elem);
                if idx >= len { return None; }
                Some(unsafe {
                    read_packed_at(buf.as_ptr() as *const u8, *start_elem + idx, *stride, *signed)
                })
            }
            _ => None,
        }
    }

    #[inline]
    pub(super) fn as_slice(&self) -> &[u64] {
        match self {
            Self::Owned(v) => v.as_slice(),
            Self::Shared { buf, start, end } => &buf[*start..*end],
            Self::PackedOwned { buf, elem_len, stride, .. } => {
                let words = (*elem_len * (*stride as usize)).div_ceil(8).min(buf.len());
                &buf[..words]
            }
            Self::PackedShared { .. } => &[],
        }
    }

    #[inline]
    pub(super) fn owned_capacity(&self) -> usize {
        match self {
            Self::Owned(v) => v.capacity(),
            Self::PackedOwned { buf, stride, .. } => (buf.capacity() * 8) / (*stride as usize),
            Self::Shared { .. } | Self::PackedShared { .. } => 0,
        }
    }

    #[inline]
    pub(super) fn owned_billed_bytes(&self) -> usize {
        match self {
            Self::Owned(v) => v.capacity().saturating_mul(8),
            Self::PackedOwned { buf, .. } => buf.capacity().saturating_mul(8),
            Self::Shared { .. } | Self::PackedShared { .. } => SLICE_VIEW_OVERHEAD_BYTES,
        }
    }

    #[inline]
    pub(super) fn readable_cap(&self) -> usize {
        match self {
            Self::Owned(v) => v.capacity(),
            Self::Shared { start, end, .. } => end - start,
            Self::PackedOwned { buf, stride, .. } => (buf.capacity() * 8) / (*stride as usize),
            Self::PackedShared { start_elem, end_elem, .. } => end_elem - start_elem,
        }
    }

    #[inline]
    pub(super) fn is_shared(&self) -> bool {
        matches!(self, Self::Shared { .. } | Self::PackedShared { .. })
    }

    #[inline]
    pub(super) fn as_owned_mut(&mut self) -> Option<&mut ArenaVec<u64>> {
        match self {
            Self::Owned(v) => Some(v),
            _ => None,
        }
    }

    #[inline]
    pub(super) fn take_owned(&mut self) -> Option<ArenaVec<u64>> {
        if self.is_shared() || self.is_packed() {
            return None;
        }
        match std::mem::replace(self, Self::Owned(ArenaVec::new_in(Arena))) {
            Self::Owned(v) => Some(v),
            _ => None,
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
        VecStorage::PackedOwned { buf, stride, .. } => {
            v.max_len.min((buf.capacity() * 8) / (*stride as usize)) as u64
        }
        VecStorage::Shared { .. } | VecStorage::PackedShared { .. } => 0,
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
        match &mut v.data {
            VecStorage::Owned(buf) => {
                let Some(target) = len.checked_mul(v.elem_slots) else {
                    ctx.fault = FAULT_INVALID_VALUE;
                    return;
                };
                if buf.len() != target {
                    if target <= buf.capacity() {
                        unsafe { buf.set_len(target); }
                    } else {
                        ctx.fault = FAULT_INVALID_VALUE;
                        return;
                    }
                }
            }
            VecStorage::Shared { start, end, .. } => {
                let Some(target) = len.checked_mul(v.elem_slots) else {
                    ctx.fault = FAULT_INVALID_VALUE;
                    return;
                };
                if *end - *start != target {
                    ctx.fault = FAULT_INVALID_VALUE;
                    return;
                }
            }
            VecStorage::PackedOwned { buf, elem_len, stride, .. } => {
                let Some(req_words) = packed_words_for(len, *stride) else {
                    ctx.fault = FAULT_INVALID_VALUE;
                    return;
                };
                if req_words > buf.capacity() {
                    ctx.fault = FAULT_INVALID_VALUE;
                    return;
                }
                if buf.len() < req_words {
                    unsafe { buf.set_len(req_words); }
                } else if req_words < buf.len() {
                    buf.truncate(req_words);
                }
                *elem_len = len;
            }
            VecStorage::PackedShared { start_elem, end_elem, .. } => {
                if *end_elem - *start_elem != len {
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
    if !ctx.vecs_len_dirty {
        return;
    }
    for idx in 0..ctx.vecs.len() {
        sync_vec_len(ctx, idx);
    }
    ctx.vecs_len_dirty = false;
}

#[inline]
pub(super) fn shrink_vec_storage(v: &mut JitVec) {
    match &mut v.data {
        VecStorage::Owned(buf) => buf.shrink_to_fit(),
        VecStorage::PackedOwned { buf, .. } => buf.shrink_to_fit(),
        _ => {}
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
    if len == cap {
        let new_cap = if cap == 0 { 2 } else { cap.saturating_mul(2) };
        let add = new_cap.saturating_sub(len).max(1);
        let _ = ctx.vecs.try_reserve_exact(add);
        let target = ctx.vecs.capacity();
        if ctx.vec_headers.capacity() < target {
            let _ = ctx.vec_headers.try_reserve_exact(target - ctx.vec_headers.len());
        }
    }
    let id = len as u64;
    ctx.vecs.push(v);
    ctx.vec_headers.push(hdr);
    ctx.vec_headers_ptr = ctx.vec_headers.as_ptr();
    id
}

/// P0-2 (1): Validate `(bytes.as_ptr() as usize) % (stride as usize) == 0` when importing external
/// byte slices (`SharedBytes` / `BinaryPool` arbitrary byte offsets) into a `PackedScalar` `JitVec`.
/// Copies into an 8B-aligned `ArenaVec<u64>` backing `PackedOwned` (guaranteeing 8B base alignment)
/// and returns `(was_aligned, vec_handle)`.
#[allow(dead_code)]
pub(crate) fn import_packed_from_external_bytes(
    ctx: &mut JitContext,
    bytes: &[u8],
    stride: u8,
    signed: bool,
    max_len: usize,
) -> Option<(bool, u64)> {
    if !matches!(stride, 1 | 2 | 4) || bytes.len() % (stride as usize) != 0 {
        ctx.fault = FAULT_INVALID_VALUE;
        return None;
    }
    let was_aligned = (bytes.as_ptr() as usize) % (stride as usize) == 0;
    let elem_len = bytes.len() / (stride as usize);
    if elem_len > max_len.min(u32::MAX as usize) {
        ctx.fault = FAULT_INVALID_VALUE;
        return None;
    }
    let words = packed_words_for(elem_len, stride)?;
    let mut buf = try_alloc_words(ctx, words)?;
    if words > 0 {
        buf.resize(words, 0);
        debug_assert_eq!((buf.as_ptr() as usize) % 8, 0, "PackedOwned base must be 8B aligned");
        unsafe {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), buf.as_mut_ptr() as *mut u8, bytes.len());
        }
    }
    let handle = push_vec(
        ctx,
        JitVec {
            elem_slots: 1,
            elem_shape_id: u32::MAX,
            max_len: max_len.min(u32::MAX as usize),
            capacity: elem_len,
            data: VecStorage::PackedOwned {
                buf,
                elem_len,
                stride,
                signed,
            },
        },
    );
    Some((was_aligned, handle))
}

pub(super) fn alloc_packed_from_words(
    ctx: &mut JitContext,
    words_src: &[u64],
    stride: u8,
    signed: bool,
) -> Option<VecStorage> {
    let elem_len = words_src.len();
    let words = packed_words_for(elem_len, stride)?;
    let mut buf = try_alloc_words(ctx, words)?;
    if words > 0 {
        buf.resize(words, 0);
        let dst = buf.as_mut_ptr() as *mut u8;
        for (i, &w) in words_src.iter().enumerate() {
            unsafe { write_packed_at(dst, i, stride, w); }
        }
    }
    Some(VecStorage::PackedOwned {
        buf,
        elem_len,
        stride,
        signed,
    })
}

pub(super) fn alloc_packed_from_values(
    ctx: &mut JitContext,
    elem: &celc_mir::sum_layout::ValueShape,
    stride: u8,
    signed: bool,
    elements: &[celc_mir::sum_layout::Value],
) -> Option<VecStorage> {
    use celc_mir::sum_layout::{FloatKind, FloatValue, Value, ValueShape};
    let elem_len = elements.len();
    let words = packed_words_for(elem_len, stride)?;
    let mut buf = try_alloc_words(ctx, words)?;
    if words > 0 {
        buf.resize(words, 0);
        let dst = buf.as_mut_ptr() as *mut u8;
        match elem {
            ValueShape::Narrow(kind) if kind.signed() => {
                for (i, item) in elements.iter().enumerate() {
                    let Value::I64(v) = item else { return None };
                    if !kind.contains(i128::from(*v)) { return None; }
                    unsafe { write_packed_at(dst, i, stride, *v as u64); }
                }
            }
            ValueShape::Narrow(kind) => {
                for (i, item) in elements.iter().enumerate() {
                    let Value::U64(v) = item else { return None };
                    if !kind.contains(i128::from(*v)) { return None; }
                    unsafe { write_packed_at(dst, i, stride, *v); }
                }
            }
            ValueShape::Float(FloatKind::F32) => {
                for (i, item) in elements.iter().enumerate() {
                    let Value::Float(FloatValue::F32(bits)) = item else { return None };
                    unsafe { write_packed_at(dst, i, stride, u64::from(*bits)); }
                }
            }
            ValueShape::Char => {
                for (i, item) in elements.iter().enumerate() {
                    let Value::Char(c) = item else { return None };
                    unsafe { write_packed_at(dst, i, stride, u64::from(*c as u32)); }
                }
            }
            _ => return None,
        }
    }
    Some(VecStorage::PackedOwned {
        buf,
        elem_len,
        stride,
        signed,
    })
}

/// Promote a flat-element `JitVec` to `VecStorage::Shared` / `VecStorage::PackedShared` (`fast_cap = 0` CoW)
/// and return an `O(1)` shared `Arc<ArenaVec<u64>>` view without copying payload bytes.
pub(super) enum SharedVecExport {
    Words {
        elem_slots: usize,
        capacity: usize,
        buf: Arc<ArenaVec<u64>>,
        start: usize,
        end: usize,
    },
    Packed {
        stride: u8,
        signed: bool,
        capacity: usize,
        buf: Arc<ArenaVec<u64>>,
        start_elem: usize,
        end_elem: usize,
    },
}

pub(super) fn share_flat_storage(
    ctx: &mut JitContext,
    idx: usize,
) -> Option<SharedVecExport> {
    sync_vec_len(ctx, idx);
    if ctx.fault != FAULT_NONE {
        return None;
    }
    let v = ctx.vecs.get_mut(idx)?;
    let elem_slots = v.elem_slots;
    let logical_cap = v.cap_elems().max(v.len());
    let out = match &mut v.data {
        VecStorage::Shared { buf, start, end } => SharedVecExport::Words {
            elem_slots,
            capacity: logical_cap,
            buf: Arc::clone(buf),
            start: *start,
            end: *end,
        },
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
            SharedVecExport::Words {
                elem_slots,
                capacity: logical_cap,
                buf: cloned,
                start: 0,
                end,
            }
        }
        VecStorage::PackedShared { buf, start_elem, end_elem, stride, signed } => SharedVecExport::Packed {
            stride: *stride,
            signed: *signed,
            capacity: logical_cap,
            buf: Arc::clone(buf),
            start_elem: *start_elem,
            end_elem: *end_elem,
        },
        VecStorage::PackedOwned { buf, elem_len, stride, signed } => {
            let elen = *elem_len;
            let st = *stride;
            let sg = *signed;
            let taken = std::mem::replace(buf, ArenaVec::new_in(Arena));
            let arc = Arc::new(taken);
            let cloned = Arc::clone(&arc);
            v.data = VecStorage::PackedShared {
                buf: arc,
                start_elem: 0,
                end_elem: elen,
                stride: st,
                signed: sg,
            };
            SharedVecExport::Packed {
                stride: st,
                signed: sg,
                capacity: logical_cap,
                buf: cloned,
                start_elem: 0,
                end_elem: elen,
            }
        }
    };
    sync_vec_header(ctx, idx);
    Some(out)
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
    pub(super) fn elem_byte_stride(&self) -> usize {
        self.data.elem_byte_stride(self.elem_slots)
    }
    #[inline]
    pub(super) fn cap_elems(&self) -> usize {
        self.capacity
    }
    #[inline]
    #[allow(dead_code)]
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

fn ensure_packed_owned(ctx: &mut JitContext, idx: usize, extra_elems: usize) -> bool {
    let (can_unwrap, cur_elems, stride, signed) = match &ctx.vecs[idx].data {
        VecStorage::PackedOwned { elem_len, stride, signed, .. } => {
            let cur = *elem_len;
            let st = *stride;
            let _ = signed;
            let Some(target_elems) = cur.checked_add(extra_elems) else {
                ctx.fault = FAULT_MEMORY;
                return false;
            };
            let Some(req_words) = packed_words_for(target_elems, st) else {
                ctx.fault = FAULT_MEMORY;
                return false;
            };
            let old_cap = match &mut ctx.vecs[idx].data {
                VecStorage::PackedOwned { buf, .. } => {
                    let oc = buf.capacity();
                    if req_words <= oc {
                        if buf.len() < req_words {
                            buf.resize(req_words, 0);
                        }
                        return true;
                    }
                    oc
                }
                _ => unreachable!(),
            };
            ctx.sync_pure_heap_bytes();
            let available = ctx.max_memory_bytes.saturating_sub(ctx.heap_bytes) / 8;
            if req_words - old_cap > available {
                ctx.fault = FAULT_MEMORY;
                return false;
            }
            let preferred = old_cap.saturating_mul(2).max(16).max(req_words);
            let new_cap = if preferred - old_cap <= available { preferred } else { req_words };
            if let VecStorage::PackedOwned { buf, .. } = &mut ctx.vecs[idx].data {
                if buf.try_reserve_exact(new_cap - buf.len()).is_err() {
                    ctx.fault = FAULT_MEMORY;
                    return false;
                }
                if buf.len() < req_words {
                    buf.resize(req_words, 0);
                }
                let final_cap = buf.capacity();
                ctx.heap_bytes += (final_cap - old_cap) * 8;
            }
            sync_vec_header(ctx, idx);
            return true;
        }
        VecStorage::PackedShared { buf, start_elem, end_elem, stride, signed } => {
            let total_words = packed_words_for(*end_elem, *stride).unwrap_or(usize::MAX);
            (
                Arc::strong_count(buf) == 1 && *start_elem == 0 && total_words == buf.len(),
                *end_elem - *start_elem,
                *stride,
                *signed,
            )
        }
        _ => return false,
    };
    if can_unwrap && extra_elems == 0 {
        let taken = std::mem::replace(
            &mut ctx.vecs[idx].data,
            VecStorage::Owned(ArenaVec::new_in(Arena)),
        );
        if let VecStorage::PackedShared { buf, .. } = taken {
            if let Ok(owned) = Arc::try_unwrap(buf) {
                ctx.vecs[idx].data = VecStorage::PackedOwned {
                    buf: owned,
                    elem_len: cur_elems,
                    stride,
                    signed,
                };
                sync_vec_header(ctx, idx);
                return true;
            }
        }
    }
    let Some(target_elems) = cur_elems.checked_add(extra_elems) else {
        ctx.fault = FAULT_MEMORY;
        return false;
    };
    let max_elems = ctx.vecs[idx].max_len;
    let alloc_elems = if extra_elems > 0 {
        cur_elems.saturating_mul(2).max(target_elems).min(max_elems)
    } else {
        target_elems
    };
    let Some(req_words) = packed_words_for(target_elems, stride) else {
        ctx.fault = FAULT_MEMORY;
        return false;
    };
    let mut alloc_words = packed_words_for(alloc_elems, stride).unwrap_or(req_words);
    if ctx.max_memory_bytes != usize::MAX {
        let budget_words = ctx.max_memory_bytes.saturating_sub(ctx.heap_bytes) / 8;
        alloc_words = alloc_words.min(budget_words).max(req_words);
    }
    let Some(mut owned) = try_alloc_words(ctx, alloc_words) else {
        return false;
    };
    if req_words > 0 {
        owned.resize(req_words, 0);
        let src_bytes = ctx.vecs[idx].data.as_byte_slice(cur_elems);
        unsafe {
            std::ptr::copy_nonoverlapping(src_bytes.as_ptr(), owned.as_mut_ptr() as *mut u8, src_bytes.len());
        }
    }
    ctx.vecs[idx].data = VecStorage::PackedOwned {
        buf: owned,
        elem_len: cur_elems,
        stride,
        signed,
    };
    sync_vec_header(ctx, idx);
    true
}

/// Detach a `Shared` slice view into a uniquely owned `ArenaVec<u64>`,
/// allocating room for `cur_len + extra_words` in a single allocation and
/// cloning any owned child handles. Leaves `ctx.vecs[idx]` untouched on fault.
fn ensure_owned(ctx: &mut JitContext, idx: usize, extra_words: usize) -> bool {
    if ctx.vecs[idx].data.is_packed() {
        return ensure_packed_owned(ctx, idx, extra_words);
    }
    let (can_unwrap, cur_len) = match &ctx.vecs[idx].data {
        VecStorage::Owned(_) => return true,
        VecStorage::Shared { buf, start, end } => (
            Arc::strong_count(buf) == 1 && *start == 0 && *end == buf.len(),
            *end - *start,
        ),
        _ => unreachable!(),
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

fn copy_packed_elements(ctx: &mut JitContext, src: usize, elem_range: Range<usize>) -> Option<VecStorage> {
    let (stride, signed) = ctx.vecs[src].data.packed_info()?;
    let count = elem_range.len();
    let words = packed_words_for(count, stride)?;
    let mut buf = try_alloc_words(ctx, words)?;
    if words > 0 {
        buf.resize(words, 0);
        let total_len = ctx.vecs[src].len();
        let src_bytes = ctx.vecs[src].data.as_byte_slice(total_len);
        let b_start = elem_range.start * (stride as usize);
        let b_len = count * (stride as usize);
        unsafe {
            std::ptr::copy_nonoverlapping(
                src_bytes.as_ptr().add(b_start),
                buf.as_mut_ptr() as *mut u8,
                b_len,
            );
        }
    }
    Some(VecStorage::PackedOwned {
        buf,
        elem_len: count,
        stride,
        signed,
    })
}

fn clone_children(ctx: &mut JitContext, data: &mut [u64], elem_slots: usize, shape_id: u32) -> Option<()> {
    if !super::deep_clone_slice_by_id(ctx, shape_id, data, elem_slots) {
        return None;
    }
    Some(())
}

fn grown_capacity(capacity: usize, needed: usize, max_len: usize) -> Option<usize> {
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
    if ctx.vecs[idx].data.is_packed() {
        return ensure_packed_owned(ctx, idx, extra_words);
    }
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
    elem_slots_arg: u32,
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
    let (slots, packed) = decode_slots_arg(elem_slots_arg);
    if let Some((stride, signed)) = packed {
        let Some(words) = packed_words_for(cap, stride) else {
            ctx.fault = FAULT_MEMORY;
            return 0;
        };
        let Some(buf) = try_alloc_words(ctx, words) else {
            return 0;
        };
        return push_vec(
            ctx,
            JitVec {
                elem_slots: 1,
                elem_shape_id: u32::MAX,
                max_len,
                capacity: cap,
                data: VecStorage::PackedOwned {
                    buf,
                    elem_len: 0,
                    stride,
                    signed,
                },
            },
        );
    }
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

pub(super) extern "C" fn jit_vec_new_splat(
    ctx: *mut JitContext,
    elem_slots_arg: u32,
    max_len: u64,
    count_raw: u64,
    elem_shape_id: u32,
) -> u64 {
    let ctx = unsafe { &mut *ctx };
    let count = count_raw as usize;
    let max_len = (max_len as usize).min(u32::MAX as usize);
    if count > max_len {
        ctx.fault = FAULT_INVALID_VALUE;
        return 0;
    }
    let (slots, packed) = decode_slots_arg(elem_slots_arg);
    if let Some((stride, signed)) = packed {
        let Some(words) = packed_words_for(count, stride) else {
            ctx.fault = FAULT_MEMORY;
            return 0;
        };
        let Some(mut buf) = try_alloc_words(ctx, words) else {
            return 0;
        };
        if words > 0 {
            buf.resize(words, 0);
            let w0 = ctx.vec_tmp[0];
            let dst = buf.as_mut_ptr() as *mut u8;
            for i in 0..count {
                unsafe { write_packed_at(dst, i, stride, w0); }
            }
        }
        return push_vec(
            ctx,
            JitVec {
                elem_slots: 1,
                elem_shape_id: u32::MAX,
                max_len,
                capacity: count,
                data: VecStorage::PackedOwned {
                    buf,
                    elem_len: count,
                    stride,
                    signed,
                },
            },
        );
    }
    let Some(words) = count.checked_mul(slots) else {
        ctx.fault = FAULT_MEMORY;
        return 0;
    };
    if slots > ctx.vec_tmp.len() && count > 0 {
        ctx.fault = FAULT_INVALID_VALUE;
        return 0;
    }
    let Some(mut data) = try_alloc_words(ctx, words) else {
        return 0;
    };
    if words > 0 {
        if slots == 1 {
            let w0 = ctx.vec_tmp[0];
            data.resize(count, w0);
        } else {
            let mut tmpl = [0u64; 64];
            if slots <= tmpl.len() {
                tmpl[..slots].copy_from_slice(&ctx.vec_tmp[..slots]);
                for _ in 0..count {
                    data.extend_from_slice(&tmpl[..slots]);
                }
            } else {
                let saved = ctx.vec_tmp[..slots].to_vec();
                for _ in 0..count {
                    data.extend_from_slice(&saved);
                }
            }
        }
        if elem_shape_id != u32::MAX && count > 1 {
            if !super::deep_clone_slice_by_id(ctx, elem_shape_id, &mut data[slots..], slots) {
                return 0;
            }
        }
    }
    push_vec(
        ctx,
        JitVec {
            elem_slots: slots,
            elem_shape_id,
            max_len,
            capacity: count,
            data: VecStorage::Owned(data),
        },
    )
}

/// Materialize an inline `[T; N]` (`N * slot_count(T) <= 8`) from `ctx.vec_tmp[..N * elem_slots]`
/// into a `JitVec` handle (for `Op::VecFrom` or `Op::Slice` on inline arrays).
pub(super) extern "C" fn jit_vec_from_inline_tmp(
    ctx: *mut JitContext,
    elem_slots_arg: u32,
    array_len: u64,
    max_len: u64,
    shape_id: u32,
    moved: u8,
) -> u64 {
    let ctx = unsafe { &mut *ctx };
    let count = array_len as usize;
    let max_len = (max_len as usize).min(u32::MAX as usize);
    if count > max_len {
        ctx.fault = FAULT_INVALID_VALUE;
        return 0;
    }
    let (slots, packed) = decode_slots_arg(elem_slots_arg);
    let Some(total_words) = count.checked_mul(slots) else {
        ctx.fault = FAULT_INVALID_VALUE;
        return 0;
    };
    if total_words > ctx.vec_tmp.len() {
        ctx.fault = FAULT_INVALID_VALUE;
        return 0;
    }
    if let Some((stride, signed)) = packed {
        let mut src = [0u64; 8];
        src[..count].copy_from_slice(&ctx.vec_tmp[..count]);
        let Some(data) = alloc_packed_from_words(ctx, &src[..count], stride, signed) else {
            return 0;
        };
        return push_vec(
            ctx,
            JitVec {
                elem_slots: 1,
                elem_shape_id: u32::MAX,
                max_len,
                capacity: count,
                data,
            },
        );
    }
    let saved = SavedSlots::copy_from(&ctx.vec_tmp[..total_words]);
    let Some(mut data) = try_alloc_words(ctx, total_words) else {
        return 0;
    };
    data.extend_from_slice(saved.as_slice());
    if moved == 0 && shape_id != u32::MAX && !data.is_empty() {
        if !super::deep_clone_slice_by_id(ctx, shape_id, &mut data, slots) {
            return 0;
        }
    }
    push_vec(
        ctx,
        JitVec {
            elem_slots: slots,
            elem_shape_id: shape_id,
            max_len,
            capacity: count,
            data: VecStorage::Owned(data),
        },
    )
}

/// P0-5 (1): Ensure `handle` is an exclusive `VecStorage::Owned` / `VecStorage::PackedOwned` buffer before an in-place lens hop.
pub(super) extern "C" fn jit_vec_ensure_owned_inplace(ctx: *mut JitContext, handle: u64) {
    let ctx = unsafe { &mut *ctx };
    let idx = handle as usize;
    if idx >= ctx.vecs.len() {
        ctx.fault = FAULT_INVALID_VALUE;
        return;
    }
    sync_vec_len(ctx, idx);
    let _ = ensure_owned(ctx, idx, 0);
}

pub(super) extern "C" fn jit_vec_clone(ctx: *mut JitContext, handle: u64) -> u64 {
    let ctx = unsafe { &mut *ctx };
    let idx = handle as usize;
    sync_vec_len(ctx, idx);
    let Some((elem_slots, elem_shape_id, max_len, capacity)) =
        ctx.vecs.get(idx).map(|v| (v.elem_slots, v.elem_shape_id, v.max_len, v.capacity))
    else {
        ctx.fault = FAULT_INVALID_VALUE;
        return 0;
    };
    if let Some((stride, signed)) = ctx.vecs[idx].data.packed_info() {
        let elen = ctx.vecs[idx].len();
        let words = packed_words_for(elen, stride).unwrap_or(0);
        if words > 4 || (elen > 0 && ctx.vecs[idx].data.is_shared()) {
            if !check_mem(ctx, SLICE_VIEW_OVERHEAD_BYTES) {
                return 0;
            }
            let shared_storage = match &mut ctx.vecs[idx].data {
                VecStorage::PackedShared { buf, start_elem, end_elem, .. } => VecStorage::PackedShared {
                    buf: Arc::clone(buf),
                    start_elem: *start_elem,
                    end_elem: *end_elem,
                    stride,
                    signed,
                },
                slot @ VecStorage::PackedOwned { .. } => {
                    let taken = match std::mem::replace(slot, VecStorage::Owned(ArenaVec::new_in(Arena))) {
                        VecStorage::PackedOwned { buf, .. } => buf,
                        _ => unreachable!(),
                    };
                    let rc = Arc::new(taken);
                    *slot = VecStorage::PackedShared {
                        buf: Arc::clone(&rc),
                        start_elem: 0,
                        end_elem: elen,
                        stride,
                        signed,
                    };
                    sync_vec_header(ctx, idx);
                    VecStorage::PackedShared {
                        buf: rc,
                        start_elem: 0,
                        end_elem: elen,
                        stride,
                        signed,
                    }
                }
                _ => unreachable!(),
            };
            return push_vec(
                ctx,
                JitVec {
                    elem_slots: 1,
                    elem_shape_id: u32::MAX,
                    max_len,
                    capacity,
                    data: shared_storage,
                },
            );
        }
        let Some(data) = copy_packed_elements(ctx, idx, 0..elen) else {
            return 0;
        };
        return push_vec(
            ctx,
            JitVec {
                elem_slots: 1,
                elem_shape_id: u32::MAX,
                max_len,
                capacity,
                data,
            },
        );
    }

    let words = ctx.vecs[idx].data.len();
    if words > 4 || (words > 0 && ctx.vecs[idx].data.is_shared()) {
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
                    _ => unreachable!(),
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
            _ => unreachable!(),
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

/// Fast path for 1-slot element `Vec<T>` push (including 1/2/4B `PackedScalar`).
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
    if let Some((stride, signed)) = vector.data.packed_info() {
        let len = vector.len();
        let max_len = vector.max_len;
        let Some(new_logical_cap) = grown_capacity(vector.capacity, len + 1, max_len) else {
            ctx.fault = FAULT_INVALID_VALUE;
            return 0;
        };
        if moved != 0 {
            if !ensure_packed_owned(ctx, idx, 1) {
                return 0;
            }
            if let VecStorage::PackedOwned { buf, elem_len, .. } = &mut ctx.vecs[idx].data {
                unsafe { write_packed_at(buf.as_mut_ptr() as *mut u8, len, stride, val); }
                *elem_len = len + 1;
            }
            ctx.vecs[idx].capacity = new_logical_cap;
            sync_vec_header(ctx, idx);
            return handle;
        }
        let Some(words) = packed_words_for(len + 1, stride) else {
            ctx.fault = FAULT_MEMORY;
            return 0;
        };
        let Some(mut buf) = try_alloc_words(ctx, words) else {
            return 0;
        };
        buf.resize(words, 0);
        let src_bytes = ctx.vecs[idx].data.as_byte_slice(len);
        unsafe {
            std::ptr::copy_nonoverlapping(src_bytes.as_ptr(), buf.as_mut_ptr() as *mut u8, src_bytes.len());
            write_packed_at(buf.as_mut_ptr() as *mut u8, len, stride, val);
        }
        return push_vec(
            ctx,
            JitVec {
                elem_slots: 1,
                elem_shape_id: u32::MAX,
                max_len,
                capacity: new_logical_cap,
                data: VecStorage::PackedOwned {
                    buf,
                    elem_len: len + 1,
                    stride,
                    signed,
                },
            },
        );
    }
    let len = vector.data.len();
    let max_len = vector.max_len;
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

pub(super) extern "C" fn jit_vec_push_tmp_len(ctx: *mut JitContext, handle: u64) -> u64 {
    let ctx_ref = unsafe { &mut *ctx };
    let idx = handle as usize;
    if ctx_ref.vecs.get(idx).is_some_and(|v| v.data.is_packed()) {
        let v0 = ctx_ref.vec_tmp[0];
        let out = jit_vec_push1(ctx, handle, v0, 1);
        if ctx_ref.fault != FAULT_NONE { return 0; }
        return ctx_ref.vec_headers[out as usize].len as u64;
    }
    let ctx = ctx_ref;
    sync_vec_len(ctx, handle as usize);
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
    unsafe { append_reserved_slots(buf, scratch, slots); }
    vector.capacity = capacity;
    sync_vec_header(ctx, idx);
    next_len as u64
}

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

pub(super) extern "C" fn jit_vec_push_tmp(ctx: *mut JitContext, handle: u64, moved: u8) -> u64 {
    let ctx_ref = unsafe { &mut *ctx };
    if ctx_ref.vecs.get(handle as usize).is_some_and(|v| v.data.is_packed()) {
        let v0 = ctx_ref.vec_tmp[0];
        return jit_vec_push1(ctx, handle, v0, moved);
    }
    if moved != 0 {
        return if jit_vec_push_tmp_len(ctx, handle) != 0 { handle } else { 0 };
    }
    let ctx = ctx_ref;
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

/// Fast path for 1-slot element `WithIndex` (including 1/2/4B `PackedScalar`).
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
        ctx.vecs.get(idx).map(|v| (v.len(), v.elem_shape_id, v.max_len, v.capacity))
    else {
        ctx.fault = FAULT_INVALID_VALUE;
        return 0;
    };
    if pos >= len {
        ctx.fault = FAULT_INVALID_VALUE;
        return 0;
    }
    if let Some((stride, _)) = ctx.vecs[idx].data.packed_info() {
        if moved != 0 {
            if !ensure_packed_owned(ctx, idx, 0) {
                return 0;
            }
            if let VecStorage::PackedOwned { buf, .. } = &mut ctx.vecs[idx].data {
                unsafe { write_packed_at(buf.as_mut_ptr() as *mut u8, pos, stride, val); }
            }
            return handle;
        }
        let Some(mut data) = copy_packed_elements(ctx, idx, 0..len) else {
            return 0;
        };
        if let VecStorage::PackedOwned { buf, .. } = &mut data {
            unsafe { write_packed_at(buf.as_mut_ptr() as *mut u8, pos, stride, val); }
        }
        return push_vec(
            ctx,
            JitVec {
                elem_slots: 1,
                elem_shape_id: u32::MAX,
                max_len,
                capacity: cap,
                data,
            },
        );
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

pub(super) extern "C" fn jit_vec_set_tmp(
    ctx: *mut JitContext,
    handle: u64,
    index_raw: u64,
    is_signed: u8,
    moved: u8,
) -> u64 {
    let ctx_ref = unsafe { &mut *ctx };
    if ctx_ref.vecs.get(handle as usize).is_some_and(|v| v.data.is_packed()) {
        let v0 = ctx_ref.vec_tmp[0];
        return jit_vec_set1(ctx, handle, index_raw, is_signed, v0, moved);
    }
    let ctx = ctx_ref;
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
        ctx.vecs.get(idx).map(|v| (v.len(), v.elem_shape_id, v.max_len, v.capacity))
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
    if let Some((stride, signed)) = ctx.vecs[idx].data.packed_info() {
        let st = stride as usize;
        if moved != 0 {
            if !ensure_packed_owned(ctx, idx, 1) { return 0; }
            if let VecStorage::PackedOwned { buf, elem_len, .. } = &mut ctx.vecs[idx].data {
                let ptr = buf.as_mut_ptr() as *mut u8;
                unsafe {
                    if pos < len {
                        std::ptr::copy(ptr.add(pos * st), ptr.add((pos + 1) * st), (len - pos) * st);
                    }
                    write_packed_at(ptr, pos, stride, val);
                }
                *elem_len = len + 1;
            }
            ctx.vecs[idx].capacity = new_logical_cap;
            sync_vec_header(ctx, idx);
            return handle;
        }
        let Some(words) = packed_words_for(len + 1, stride) else { ctx.fault = FAULT_MEMORY; return 0; };
        let Some(mut buf) = try_alloc_words(ctx, words) else { return 0; };
        buf.resize(words, 0);
        let src_bytes = ctx.vecs[idx].data.as_byte_slice(len);
        let dst = buf.as_mut_ptr() as *mut u8;
        unsafe {
            if pos > 0 {
                std::ptr::copy_nonoverlapping(src_bytes.as_ptr(), dst, pos * st);
            }
            write_packed_at(dst, pos, stride, val);
            if pos < len {
                std::ptr::copy_nonoverlapping(src_bytes.as_ptr().add(pos * st), dst.add((pos + 1) * st), (len - pos) * st);
            }
        }
        return push_vec(
            ctx,
            JitVec {
                elem_slots: 1,
                elem_shape_id: u32::MAX,
                max_len,
                capacity: new_logical_cap,
                data: VecStorage::PackedOwned {
                    buf,
                    elem_len: len + 1,
                    stride,
                    signed,
                },
            },
        );
    }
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

pub(super) extern "C" fn jit_vec_insert_tmp(
    ctx: *mut JitContext,
    handle: u64,
    index_raw: u64,
    is_signed: u8,
    moved: u8,
) -> u64 {
    let ctx_ref = unsafe { &mut *ctx };
    if ctx_ref.vecs.get(handle as usize).is_some_and(|v| v.data.is_packed()) {
        let v0 = ctx_ref.vec_tmp[0];
        return jit_vec_insert1(ctx, handle, index_raw, is_signed, v0, moved);
    }
    let ctx = ctx_ref;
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

pub(super) extern "C" fn jit_vec_eq(
    ctx: *mut JitContext,
    left: u64,
    right: u64,
    elem_plan_id: u32,
) -> u8 {
    if left == right {
        return 1;
    }
    let ctx = unsafe { &mut *ctx };
    sync_vec_len(ctx, left as usize);
    sync_vec_len(ctx, right as usize);
    let (Some(a), Some(b)) = (ctx.vecs.get(left as usize), ctx.vecs.get(right as usize)) else {
        return 0;
    };
    let len = a.len();
    if a.elem_slots != b.elem_slots || len != b.len() {
        return 0;
    }
    if a.data.is_packed() || b.data.is_packed() {
        if elem_plan_id == u32::MAX && a.elem_byte_stride() == b.elem_byte_stride() {
            return u8::from(a.data.as_byte_slice(len) == b.data.as_byte_slice(len));
        }
        let mut sa = Vec::with_capacity(len);
        let mut sb = Vec::with_capacity(len);
        for i in 0..len {
            sa.push(a.data.read_packed_elem(i).unwrap_or(0));
            sb.push(b.data.read_packed_elem(i).unwrap_or(0));
        }
        if elem_plan_id == u32::MAX {
            return u8::from(sa == sb);
        }
        for (va, vb) in sa.into_iter().zip(sb) {
            if va != vb && !super::slots_equal_by_id(ctx, elem_plan_id, &[va], &[vb]) {
                return 0;
            }
        }
        return 1;
    }
    if elem_plan_id == u32::MAX {
        return u8::from(a.data.as_slice() == b.data.as_slice());
    }
    let elem_slots = a.elem_slots;
    let total = len * elem_slots;
    let sa: Vec<u64> = a.data.as_slice()[..total].to_vec();
    let sb: Vec<u64> = b.data.as_slice()[..total].to_vec();
    for (ca, cb) in sa.chunks_exact(elem_slots).zip(sb.chunks_exact(elem_slots)) {
        if ca != cb && !super::slots_equal_by_id(ctx, elem_plan_id, ca, cb) {
            return 0;
        }
    }
    1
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
    if let Some((stride, signed)) = ctx.vecs[idx].data.packed_info() {
        if slice_len == 0 {
            return push_vec(
                ctx,
                JitVec {
                    elem_slots: 1,
                    elem_shape_id: u32::MAX,
                    max_len,
                    capacity: 0,
                    data: VecStorage::PackedOwned {
                        buf: ArenaVec::new_in(Arena),
                        elem_len: 0,
                        stride,
                        signed,
                    },
                },
            );
        }
        if !check_mem(ctx, SLICE_VIEW_OVERHEAD_BYTES) {
            return 0;
        }
        let (buf, base_start) = match &mut ctx.vecs[idx].data {
            VecStorage::PackedShared { buf, start_elem: s, .. } => (Arc::clone(buf), *s),
            slot @ VecStorage::PackedOwned { .. } => {
                let (taken, elen) = match std::mem::replace(slot, VecStorage::Owned(ArenaVec::new_in(Arena))) {
                    VecStorage::PackedOwned { buf, elem_len, .. } => (buf, elem_len),
                    _ => unreachable!(),
                };
                let rc = Arc::new(taken);
                *slot = VecStorage::PackedShared {
                    buf: Arc::clone(&rc),
                    start_elem: 0,
                    end_elem: elen,
                    stride,
                    signed,
                };
                sync_vec_header(ctx, idx);
                (rc, 0)
            }
            _ => unreachable!(),
        };
        return push_vec(
            ctx,
            JitVec {
                elem_slots: 1,
                elem_shape_id: u32::MAX,
                max_len,
                capacity: slice_len,
                data: VecStorage::PackedShared {
                    buf,
                    start_elem: base_start + start,
                    end_elem: base_start + end,
                    stride,
                    signed,
                },
            },
        );
    }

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
                _ => {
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
        _ => unreachable!(),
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

/// Build a 2-word `Slice<T>` `(w0 = base_vec_handle, w1 = (start << 32) | len)` from a
/// `Vec<T>` or heap `Array<T, N>`. Returns `w0` in `rax` and writes `w1` to `ctx.wide_tmp[0]`.
/// Empty slices are canonicalized to `(u64::MAX, 0)` per `P0-4`.
pub(super) extern "C" fn jit_slice_from_vec(
    ctx: *mut JitContext,
    handle: u64,
    start_raw: u64,
    start_signed: u8,
    end_raw: u64,
    end_signed: u8,
    shape_id: u32,
    moved: u8,
) -> u64 {
    let ctx = unsafe { &mut *ctx };
    let idx = handle as usize;
    sync_vec_len(ctx, idx);
    if ctx.fault != FAULT_NONE {
        ctx.wide_tmp[0] = 0;
        return u64::MAX;
    }
    let (Some(start), Some(end)) = (
        parse_index(ctx, start_raw, start_signed),
        parse_index(ctx, end_raw, end_signed),
    ) else {
        ctx.wide_tmp[0] = 0;
        return u64::MAX;
    };
    let Some((elem_slots, max_len, len)) =
        ctx.vecs.get(idx).map(|v| (v.elem_slots, v.max_len, v.len()))
    else {
        ctx.fault = FAULT_INVALID_VALUE;
        ctx.wide_tmp[0] = 0;
        return u64::MAX;
    };
    if start > end || end > len {
        ctx.fault = FAULT_INVALID_VALUE;
        ctx.wide_tmp[0] = 0;
        return u64::MAX;
    }
    let slice_len = end - start;
    if slice_len == 0 {
        ctx.wide_tmp[0] = 0;
        return u64::MAX;
    }
    let Some(meta) = super::pack_slice_meta(start, slice_len) else {
        ctx.fault = FAULT_INVALID_VALUE;
        ctx.wide_tmp[0] = 0;
        return u64::MAX;
    };

    if let Some((stride, signed)) = ctx.vecs[idx].data.packed_info() {
        if moved != 0 {
            if let Some(hdr) = ctx.vec_headers.get_mut(idx) {
                hdr.fast_cap = 0;
            }
            ctx.wide_tmp[0] = meta;
            return handle;
        }
        if !check_mem(ctx, SLICE_VIEW_OVERHEAD_BYTES) {
            ctx.wide_tmp[0] = 0;
            return u64::MAX;
        }
        let (buf, base_start, base_end) = match &mut ctx.vecs[idx].data {
            VecStorage::PackedShared { buf, start_elem: s, end_elem: e, .. } => {
                (Arc::clone(buf), *s, *e)
            }
            slot @ VecStorage::PackedOwned { .. } => {
                let (taken, elen) = match std::mem::replace(slot, VecStorage::Owned(ArenaVec::new_in(Arena))) {
                    VecStorage::PackedOwned { buf, elem_len, .. } => (buf, elem_len),
                    _ => unreachable!(),
                };
                let rc = Arc::new(taken);
                *slot = VecStorage::PackedShared {
                    buf: Arc::clone(&rc),
                    start_elem: 0,
                    end_elem: elen,
                    stride,
                    signed,
                };
                sync_vec_header(ctx, idx);
                (rc, 0, elen)
            }
            _ => unreachable!(),
        };
        let frozen_h = push_vec(
            ctx,
            JitVec {
                elem_slots: 1,
                elem_shape_id: u32::MAX,
                max_len,
                capacity: base_end - base_start,
                data: VecStorage::PackedShared {
                    buf,
                    start_elem: base_start,
                    end_elem: base_end,
                    stride,
                    signed,
                },
            },
        );
        ctx.wide_tmp[0] = meta;
        return frozen_h;
    }

    if moved != 0 {
        // Consumed source Vec: promote Owned -> Shared in place so `fast_cap == 0` and
        // `Demote-on-Extract` protects any nested children without allocating a new JitVec!
        if matches!(ctx.vecs[idx].data, VecStorage::Owned(_)) {
            let taken = match std::mem::replace(
                &mut ctx.vecs[idx].data,
                VecStorage::Owned(ArenaVec::new_in(Arena)),
            ) {
                VecStorage::Owned(v) => v,
                _ => unreachable!(),
            };
            let full_end = taken.len();
            ctx.vecs[idx].data = VecStorage::Shared {
                buf: Arc::new(taken),
                start: 0,
                end: full_end,
            };
            ctx.vecs[idx].elem_shape_id = shape_id;
            sync_vec_header(ctx, idx);
        } else if let Some(hdr) = ctx.vec_headers.get_mut(idx) {
            hdr.fast_cap = 0;
        }
        ctx.wide_tmp[0] = meta;
        return handle;
    }

    if !check_mem(ctx, SLICE_VIEW_OVERHEAD_BYTES) {
        ctx.wide_tmp[0] = 0;
        return u64::MAX;
    }
    let (buf, base_start, base_end) = match &mut ctx.vecs[idx].data {
        VecStorage::Shared { buf, start: s, end: e } => (Arc::clone(buf), *s, *e),
        slot @ VecStorage::Owned(_) => {
            let taken = match std::mem::replace(slot, VecStorage::Owned(ArenaVec::new_in(Arena))) {
                VecStorage::Owned(v) => v,
                _ => unreachable!(),
            };
            let full_end = taken.len();
            let rc = Arc::new(taken);
            *slot = VecStorage::Shared {
                buf: Arc::clone(&rc),
                start: 0,
                end: full_end,
            };
            sync_vec_header(ctx, idx);
            (rc, 0, full_end)
        }
        _ => unreachable!(),
    };
    let frozen_h = push_vec(
        ctx,
        JitVec {
            elem_slots,
            elem_shape_id: shape_id,
            max_len,
            capacity: (base_end - base_start) / elem_slots,
            data: VecStorage::Shared {
                buf,
                start: base_start,
                end: base_end,
            },
        },
    );
    ctx.wide_tmp[0] = meta;
    frozen_h
}

pub(super) extern "C" fn jit_slice_eq(
    ctx: *mut JitContext,
    lw0: u64,
    lw1: u64,
    rw0: u64,
    rw1: u64,
    elem_plan_id: u32,
) -> u8 {
    let (ls, llen) = super::unpack_slice_meta(lw1);
    let (rs, rlen) = super::unpack_slice_meta(rw1);
    if llen != rlen {
        return 0;
    }
    if llen == 0 {
        return 1;
    }
    if lw0 == rw0 && ls == rs {
        return 1;
    }
    if lw0 == u64::MAX || rw0 == u64::MAX {
        return 0;
    }
    let ctx = unsafe { &mut *ctx };
    let (li, ri) = (lw0 as usize, rw0 as usize);
    sync_vec_len(ctx, li);
    sync_vec_len(ctx, ri);
    let (Some(a), Some(b)) = (ctx.vecs.get(li), ctx.vecs.get(ri)) else {
        return 0;
    };
    if a.elem_slots != b.elem_slots || ls + llen > a.len() || rs + rlen > b.len() {
        return 0;
    }
    if a.data.is_packed() || b.data.is_packed() {
        if elem_plan_id == u32::MAX && a.elem_byte_stride() == b.elem_byte_stride() {
            let st = a.elem_byte_stride();
            let ab = &a.data.as_byte_slice(ls + llen)[ls * st..(ls + llen) * st];
            let bb = &b.data.as_byte_slice(rs + rlen)[rs * st..(rs + rlen) * st];
            return u8::from(ab == bb);
        }
        let mut sa = Vec::with_capacity(llen);
        let mut sb = Vec::with_capacity(rlen);
        for i in 0..llen {
            sa.push(a.data.read_packed_elem(ls + i).unwrap_or(0));
            sb.push(b.data.read_packed_elem(rs + i).unwrap_or(0));
        }
        if elem_plan_id == u32::MAX {
            return u8::from(sa == sb);
        }
        for (va, vb) in sa.into_iter().zip(sb) {
            if va != vb && !super::slots_equal_by_id(ctx, elem_plan_id, &[va], &[vb]) {
                return 0;
            }
        }
        return 1;
    }
    let es = a.elem_slots;
    let aslice = &a.data.as_slice()[ls * es..(ls + llen) * es];
    let bslice = &b.data.as_slice()[rs * es..(rs + rlen) * es];
    if elem_plan_id == u32::MAX {
        return u8::from(aslice == bslice);
    }
    let sa = aslice.to_vec();
    let sb = bslice.to_vec();
    for (ca, cb) in sa.chunks_exact(es).zip(sb.chunks_exact(es)) {
        if ca != cb && !super::slots_equal_by_id(ctx, elem_plan_id, ca, cb) {
            return 0;
        }
    }
    1
}

pub(super) extern "C" fn jit_vec_from_slice(
    ctx: *mut JitContext,
    w0: u64,
    w1: u64,
    max_len: u64,
    encoded_slots: u32,
    shape_id: u32,
) -> u64 {
    let ctx = unsafe { &mut *ctx };
    let (start, count) = super::unpack_slice_meta(w1);
    if count > max_len as usize {
        ctx.fault = FAULT_INVALID_VALUE;
        return 0;
    }
    let max_len_clamped = (max_len as usize).min(u32::MAX as usize);
    if count == 0 {
        let stride = ((encoded_slots >> PACKED_STRIDE_SHIFT) & 0xF) as u8;
        if matches!(stride, 1 | 2 | 4) {
            let signed = (encoded_slots & PACKED_SIGNED_BIT) != 0;
            return push_vec(
                ctx,
                JitVec {
                    elem_slots: 1,
                    elem_shape_id: u32::MAX,
                    max_len: max_len_clamped,
                    capacity: 0,
                    data: VecStorage::PackedOwned {
                        buf: ArenaVec::new_in(Arena),
                        elem_len: 0,
                        stride,
                        signed,
                    },
                },
            );
        }
        return push_vec(
            ctx,
            JitVec {
                elem_slots: (encoded_slots as usize).max(1),
                elem_shape_id: shape_id,
                max_len: max_len_clamped,
                capacity: 0,
                data: VecStorage::Owned(ArenaVec::new_in(Arena)),
            },
        );
    }
    if w0 == u64::MAX {
        ctx.fault = FAULT_INVALID_VALUE;
        return 0;
    }
    let idx = w0 as usize;
    sync_vec_len(ctx, idx);
    let Some(src) = ctx.vecs.get(idx) else {
        ctx.fault = FAULT_INVALID_VALUE;
        return 0;
    };
    let elem_slots = src.elem_slots;
    if start.saturating_add(count) > src.len() {
        ctx.fault = FAULT_INVALID_VALUE;
        return 0;
    }
    if src.data.is_packed() {
        let Some(data) = copy_packed_elements(ctx, idx, start..start + count) else {
            return 0;
        };
        return push_vec(
            ctx,
            JitVec {
                elem_slots: 1,
                elem_shape_id: u32::MAX,
                max_len: max_len_clamped,
                capacity: count,
                data,
            },
        );
    }
    let Some(data) = copy_elements(ctx, idx, start * elem_slots..(start + count) * elem_slots, shape_id) else {
        return 0;
    };
    push_vec(
        ctx,
        JitVec {
            elem_slots,
            elem_shape_id: shape_id,
            max_len: max_len_clamped,
            capacity: count,
            data: VecStorage::Owned(data),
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
    let idx = handle as usize;
    sync_vec_len(ctx, idx);
    let Some(src) = ctx.vecs.get(idx) else {
        ctx.fault = FAULT_INVALID_VALUE;
        return 0;
    };
    let elem_slots = src.elem_slots;
    let count = src.len();
    if count > max_len as usize {
        ctx.fault = FAULT_INVALID_VALUE;
        return 0;
    }
    if src.data.is_packed() {
        let Some(data) = copy_packed_elements(ctx, idx, 0..count) else {
            return 0;
        };
        return push_vec(
            ctx,
            JitVec {
                elem_slots: 1,
                elem_shape_id: u32::MAX,
                max_len: (max_len as usize).min(u32::MAX as usize),
                capacity: count,
                data,
            },
        );
    }
    let Some(data) = copy_elements(ctx, idx, 0..count * elem_slots, shape_id) else {
        return 0;
    };
    push_vec(
        ctx,
        JitVec {
            elem_slots,
            elem_shape_id: shape_id,
            max_len: (max_len as usize).min(u32::MAX as usize),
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
    if let Some((stride, signed)) = ctx.vecs[idx].data.packed_info() {
        if moved != 0 {
            match &mut ctx.vecs[idx].data {
                VecStorage::PackedOwned { elem_len, buf, .. } => {
                    *elem_len = 0;
                    buf.clear();
                }
                slot @ VecStorage::PackedShared { .. } => {
                    *slot = VecStorage::PackedOwned {
                        buf: ArenaVec::new_in(Arena),
                        elem_len: 0,
                        stride,
                        signed,
                    };
                }
                _ => {}
            }
            if reset_capacity != 0 { ctx.vecs[idx].capacity = 0; }
            sync_vec_header(ctx, idx);
            return handle;
        }
        let new_cap = if reset_capacity != 0 { 0 } else { cap };
        return push_vec(
            ctx,
            JitVec {
                elem_slots: 1,
                elem_shape_id: u32::MAX,
                max_len,
                capacity: new_cap,
                data: VecStorage::PackedOwned {
                    buf: ArenaVec::new_in(Arena),
                    elem_len: 0,
                    stride,
                    signed,
                },
            },
        );
    }
    if moved != 0 {
        match &mut ctx.vecs[idx].data {
            VecStorage::Owned(buf) => buf.clear(),
            slot @ VecStorage::Shared { .. } => {
                *slot = VecStorage::Owned(ArenaVec::new_in(Arena));
            }
            _ => {}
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
    if let Some((stride, signed)) = ctx.vecs[idx].data.packed_info() {
        if moved != 0 {
            if !ensure_packed_owned(ctx, idx, additional) {
                return 0;
            }
            ctx.vecs[idx].capacity = new_logical_cap;
            sync_vec_header(ctx, idx);
            return handle;
        }
        let Some(words) = packed_words_for(needed, stride) else { ctx.fault = FAULT_MEMORY; return 0; };
        let Some(mut buf) = try_alloc_words(ctx, words) else { return 0; };
        let used_words = packed_words_for(len, stride).unwrap_or(0);
        if used_words > 0 {
            buf.resize(used_words, 0);
            let src_bytes = ctx.vecs[idx].data.as_byte_slice(len);
            unsafe {
                std::ptr::copy_nonoverlapping(src_bytes.as_ptr(), buf.as_mut_ptr() as *mut u8, src_bytes.len());
            }
        }
        return push_vec(
            ctx,
            JitVec {
                elem_slots: 1,
                elem_shape_id: u32::MAX,
                max_len,
                capacity: new_logical_cap,
                data: VecStorage::PackedOwned {
                    buf,
                    elem_len: len,
                    stride,
                    signed,
                },
            },
        );
    }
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

pub(super) extern "C" fn jit_vec_extend_slice(
    raw_ctx: *mut JitContext,
    handle: u64,
    w0: u64,
    w1: u64,
    moved: u8,
    shape_id: u32,
) -> u64 {
    let ctx = unsafe { &mut *raw_ctx };
    let idx = handle as usize;
    sync_vec_len(ctx, idx);
    let (ostart, olen) = super::unpack_slice_meta(w1);
    if olen == 0 {
        if moved != 0 {
            return handle;
        }
        return jit_vec_clone(raw_ctx, handle);
    }
    if w0 == u64::MAX {
        ctx.fault = FAULT_INVALID_VALUE;
        return 0;
    }
    let oidx = w0 as usize;
    sync_vec_len(ctx, oidx);
    let (Some((len, max_len, slots, cap)), Some(ofull_len)) = (
        ctx.vecs.get(idx).map(|v| (v.len(), v.max_len, v.elem_slots, v.capacity)),
        ctx.vecs.get(oidx).map(JitVec::len),
    ) else {
        ctx.fault = FAULT_INVALID_VALUE;
        return 0;
    };
    if ostart.saturating_add(olen) > ofull_len {
        ctx.fault = FAULT_INVALID_VALUE;
        return 0;
    }
    let Some(total) = len.checked_add(olen) else {
        ctx.fault = FAULT_INVALID_VALUE;
        return 0;
    };
    let Some(new_logical_cap) = grown_capacity(cap, total, max_len) else {
        ctx.fault = FAULT_INVALID_VALUE;
        return 0;
    };
    if let Some((stride, signed)) = ctx.vecs[idx].data.packed_info() {
        let st = stride as usize;
        if moved != 0 {
            if !ensure_packed_owned(ctx, idx, olen) {
                return 0;
            }
            let src_bytes = ctx.vecs[oidx].data.as_byte_slice(ostart + olen)[ostart * st..(ostart + olen) * st].to_vec();
            if let VecStorage::PackedOwned { buf, elem_len, .. } = &mut ctx.vecs[idx].data {
                let ptr = buf.as_mut_ptr() as *mut u8;
                unsafe {
                    std::ptr::copy_nonoverlapping(src_bytes.as_ptr(), ptr.add(len * st), src_bytes.len());
                }
                *elem_len = total;
            }
            ctx.vecs[idx].capacity = new_logical_cap;
            sync_vec_header(ctx, idx);
            return handle;
        }
        let Some(words) = packed_words_for(total, stride) else { ctx.fault = FAULT_MEMORY; return 0; };
        let Some(mut buf) = try_alloc_words(ctx, words) else { return 0; };
        if words > 0 {
            buf.resize(words, 0);
            let a_bytes = ctx.vecs[idx].data.as_byte_slice(len);
            let b_bytes = &ctx.vecs[oidx].data.as_byte_slice(ostart + olen)[ostart * st..(ostart + olen) * st];
            let dst = buf.as_mut_ptr() as *mut u8;
            unsafe {
                if !a_bytes.is_empty() {
                    std::ptr::copy_nonoverlapping(a_bytes.as_ptr(), dst, a_bytes.len());
                }
                if !b_bytes.is_empty() {
                    std::ptr::copy_nonoverlapping(b_bytes.as_ptr(), dst.add(a_bytes.len()), b_bytes.len());
                }
            }
        }
        return push_vec(
            ctx,
            JitVec {
                elem_slots: 1,
                elem_shape_id: u32::MAX,
                max_len,
                capacity: new_logical_cap,
                data: VecStorage::PackedOwned {
                    buf,
                    elem_len: total,
                    stride,
                    signed,
                },
            },
        );
    }
    let Some(extra_words) = olen.checked_mul(slots) else {
        ctx.fault = FAULT_MEMORY;
        return 0;
    };
    let o_word_start = ostart * slots;
    let o_word_end = o_word_start + extra_words;
    if moved != 0 {
        if !ensure_owned(ctx, idx, extra_words) {
            return 0;
        }
        let mut tail = ctx.vecs[oidx].data.as_slice()[o_word_start..o_word_end].to_vec();
        if clone_children(ctx, &mut tail, slots, shape_id).is_none() {
            return 0;
        }
        if let Some(buf) = ctx.vecs[idx].data.as_owned_mut() {
            buf.extend_from_slice(&tail);
        }
        ctx.vecs[idx].capacity = new_logical_cap;
        sync_vec_header(ctx, idx);
        return handle;
    }
    let Some(total_words) = total.checked_mul(slots) else {
        ctx.fault = FAULT_MEMORY;
        return 0;
    };
    let Some(mut data) = try_alloc_words(ctx, total_words) else {
        return 0;
    };
    data.extend_from_slice(&ctx.vecs[idx].data.as_slice()[..len * slots]);
    data.extend_from_slice(&ctx.vecs[oidx].data.as_slice()[o_word_start..o_word_end]);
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
    if let Some((stride, signed)) = ctx.vecs[idx].data.packed_info() {
        let st = stride as usize;
        if moved != 0 {
            if !ensure_packed_owned(ctx, idx, olen) {
                return 0;
            }
            if olen > 0 {
                if idx == oidx {
                    if let VecStorage::PackedOwned { buf, elem_len, .. } = &mut ctx.vecs[idx].data {
                        let ptr = buf.as_mut_ptr() as *mut u8;
                        unsafe {
                            std::ptr::copy_nonoverlapping(ptr, ptr.add(len * st), olen * st);
                        }
                        *elem_len = total;
                    }
                } else {
                    let src_bytes = ctx.vecs[oidx].data.as_byte_slice(olen).to_vec();
                    if let VecStorage::PackedOwned { buf, elem_len, .. } = &mut ctx.vecs[idx].data {
                        let ptr = buf.as_mut_ptr() as *mut u8;
                        unsafe {
                            std::ptr::copy_nonoverlapping(src_bytes.as_ptr(), ptr.add(len * st), src_bytes.len());
                        }
                        *elem_len = total;
                    }
                }
            }
            ctx.vecs[idx].capacity = new_logical_cap;
            sync_vec_header(ctx, idx);
            return handle;
        }
        let Some(words) = packed_words_for(total, stride) else { ctx.fault = FAULT_MEMORY; return 0; };
        let Some(mut buf) = try_alloc_words(ctx, words) else { return 0; };
        if words > 0 {
            buf.resize(words, 0);
            let a_bytes = ctx.vecs[idx].data.as_byte_slice(len);
            let b_bytes = ctx.vecs[oidx].data.as_byte_slice(olen);
            let dst = buf.as_mut_ptr() as *mut u8;
            unsafe {
                if !a_bytes.is_empty() {
                    std::ptr::copy_nonoverlapping(a_bytes.as_ptr(), dst, a_bytes.len());
                }
                if !b_bytes.is_empty() {
                    std::ptr::copy_nonoverlapping(b_bytes.as_ptr(), dst.add(a_bytes.len()), b_bytes.len());
                }
            }
        }
        return push_vec(
            ctx,
            JitVec {
                elem_slots: 1,
                elem_shape_id: u32::MAX,
                max_len,
                capacity: new_logical_cap,
                data: VecStorage::PackedOwned {
                    buf,
                    elem_len: total,
                    stride,
                    signed,
                },
            },
        );
    }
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
    let Some((slots, elem_shape_id, max_len, cap, cur_len)) =
        ctx.vecs.get(idx).map(|v| (v.elem_slots, v.elem_shape_id, v.max_len, v.capacity, v.len()))
    else {
        ctx.fault = FAULT_INVALID_VALUE;
        return 0;
    };
    if ctx.vecs[idx].data.is_packed() {
        let keep_elems = new_len.min(cur_len);
        if moved != 0 {
            match &mut ctx.vecs[idx].data {
                VecStorage::PackedOwned { buf, elem_len, stride, .. } => {
                    *elem_len = keep_elems;
                    let req_words = packed_words_for(keep_elems, *stride).unwrap_or(0);
                    buf.truncate(req_words);
                }
                VecStorage::PackedShared { start_elem, end_elem, .. } => {
                    *end_elem = start_elem.saturating_add(keep_elems).min(*end_elem);
                }
                _ => {}
            }
            sync_vec_header(ctx, idx);
            return handle;
        }
        let Some(data) = copy_packed_elements(ctx, idx, 0..keep_elems) else { return 0; };
        return push_vec(
            ctx,
            JitVec {
                elem_slots: 1,
                elem_shape_id: u32::MAX,
                max_len,
                capacity: cap,
                data,
            },
        );
    }
    let keep = new_len.saturating_mul(slots);
    if moved != 0 {
        match &mut ctx.vecs[idx].data {
            VecStorage::Owned(buf) => buf.truncate(keep),
            VecStorage::Shared { start, end, .. } => {
                *end = start.saturating_add(keep).min(*end);
            }
            _ => {}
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
    let Some((slots, elem_shape_id, max_len, cap, len)) =
        ctx.vecs.get(idx).map(|v| (v.elem_slots, v.elem_shape_id, v.max_len, v.capacity, v.len()))
    else {
        ctx.fault = FAULT_INVALID_VALUE;
        return 0;
    };
    if let Some((stride, signed)) = ctx.vecs[idx].data.packed_info() {
        let rev_packed = |ptr: *mut u8, count: usize| {
            for i in 0..count / 2 {
                let j = count - 1 - i;
                unsafe {
                    let a = read_packed_at(ptr, i, stride, signed);
                    let b = read_packed_at(ptr, j, stride, signed);
                    write_packed_at(ptr, i, stride, b);
                    write_packed_at(ptr, j, stride, a);
                }
            }
        };
        if moved != 0 {
            if !ensure_packed_owned(ctx, idx, 0) { return 0; }
            if let VecStorage::PackedOwned { buf, .. } = &mut ctx.vecs[idx].data {
                rev_packed(buf.as_mut_ptr() as *mut u8, len);
            }
            return handle;
        }
        let Some(mut data) = copy_packed_elements(ctx, idx, 0..len) else { return 0; };
        if let VecStorage::PackedOwned { buf, .. } = &mut data {
            rev_packed(buf.as_mut_ptr() as *mut u8, len);
        }
        return push_vec(
            ctx,
            JitVec {
                elem_slots: 1,
                elem_shape_id: u32::MAX,
                max_len,
                capacity: cap,
                data,
            },
        );
    }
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
    if let Some((stride, signed)) = ctx.vecs[idx].data.packed_info() {
        let swap_packed = |ptr: *mut u8| {
            if l != r {
                unsafe {
                    let a = read_packed_at(ptr, l, stride, signed);
                    let b = read_packed_at(ptr, r, stride, signed);
                    write_packed_at(ptr, l, stride, b);
                    write_packed_at(ptr, r, stride, a);
                }
            }
        };
        if moved != 0 {
            if l != r {
                if !ensure_packed_owned(ctx, idx, 0) {
                    return 0;
                }
                if let VecStorage::PackedOwned { buf, .. } = &mut ctx.vecs[idx].data {
                    swap_packed(buf.as_mut_ptr() as *mut u8);
                }
            }
            return handle;
        }
        let Some(mut data) = copy_packed_elements(ctx, idx, 0..len) else { return 0; };
        if let VecStorage::PackedOwned { buf, .. } = &mut data {
            swap_packed(buf.as_mut_ptr() as *mut u8);
        }
        return push_vec(
            ctx,
            JitVec {
                elem_slots: 1,
                elem_shape_id: u32::MAX,
                max_len,
                capacity: cap,
                data,
            },
        );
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

pub(super) extern "C" fn jit_vec_pop(ctx: *mut JitContext, handle: u64, moved: u8) -> u64 {
    let ctx = unsafe { &mut *ctx };
    sync_vec_len(ctx, handle as usize);
    let idx = handle as usize;
    let Some((len, slots, elem_shape_id, max_len, cap)) =
        ctx.vecs.get(idx).map(|v| (v.len(), v.elem_slots, v.elem_shape_id, v.max_len, v.capacity))
    else {
        ctx.fault = FAULT_INVALID_VALUE;
        return 0;
    };
    if let Some((stride, signed)) = ctx.vecs[idx].data.packed_info() {
        if len == 0 {
            ctx.wide_tmp[0] = 0;
            if moved != 0 {
                return handle;
            }
            return push_vec(
                ctx,
                JitVec {
                    elem_slots: 1,
                    elem_shape_id: u32::MAX,
                    max_len,
                    capacity: cap,
                    data: VecStorage::PackedOwned {
                        buf: ArenaVec::new_in(Arena),
                        elem_len: 0,
                        stride,
                        signed,
                    },
                },
            );
        }
        let val = ctx.vecs[idx].data.read_packed_elem(len - 1).unwrap_or(0);
        if moved != 0 {
            match &mut ctx.vecs[idx].data {
                VecStorage::PackedOwned { buf, elem_len, .. } => {
                    *elem_len = len - 1;
                    let req_words = packed_words_for(len - 1, stride).unwrap_or(0);
                    buf.truncate(req_words);
                }
                VecStorage::PackedShared { end_elem, .. } => {
                    *end_elem -= 1;
                }
                _ => {}
            }
            ctx.vec_tmp[0] = val;
            ctx.wide_tmp[0] = 1;
            sync_vec_header(ctx, idx);
            return handle;
        }
        let Some(data) = copy_packed_elements(ctx, idx, 0..(len - 1)) else { return 0; };
        ctx.vec_tmp[0] = val;
        ctx.wide_tmp[0] = 1;
        return push_vec(
            ctx,
            JitVec {
                elem_slots: 1,
                elem_shape_id: u32::MAX,
                max_len,
                capacity: cap,
                data,
            },
        );
    }
    if moved != 0 && slots == 1 {
        if let VecStorage::Owned(buf) = &mut ctx.vecs[idx].data {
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
    if let Some((stride, signed)) = ctx.vecs[idx].data.packed_info() {
        let removed_val = ctx.vecs[idx].data.read_packed_elem(pos).unwrap_or(0);
        let st = stride as usize;
        if moved != 0 {
            if (pos == 0 || pos + 1 == len)
                && matches!(ctx.vecs[idx].data, VecStorage::PackedShared { .. })
            {
                ctx.vec_tmp[0] = removed_val;
                if let VecStorage::PackedShared { start_elem, end_elem, .. } = &mut ctx.vecs[idx].data {
                    if pos == 0 { *start_elem += 1; } else { *end_elem -= 1; }
                }
                sync_vec_header(ctx, idx);
                return handle;
            }
            if !ensure_packed_owned(ctx, idx, 0) {
                return 0;
            }
            if let VecStorage::PackedOwned { buf, elem_len, .. } = &mut ctx.vecs[idx].data {
                let ptr = buf.as_mut_ptr() as *mut u8;
                if pos + 1 < len {
                    unsafe {
                        std::ptr::copy(ptr.add((pos + 1) * st), ptr.add(pos * st), (len - 1 - pos) * st);
                    }
                }
                *elem_len = len - 1;
                let req_words = packed_words_for(len - 1, stride).unwrap_or(0);
                buf.truncate(req_words);
            }
            ctx.vec_tmp[0] = removed_val;
            sync_vec_header(ctx, idx);
            return handle;
        }
        let Some(words) = packed_words_for(len - 1, stride) else { ctx.fault = FAULT_MEMORY; return 0; };
        let Some(mut buf) = try_alloc_words(ctx, words) else { return 0; };
        if words > 0 {
            buf.resize(words, 0);
            let src_bytes = ctx.vecs[idx].data.as_byte_slice(len);
            let dst = buf.as_mut_ptr() as *mut u8;
            unsafe {
                if pos > 0 {
                    std::ptr::copy_nonoverlapping(src_bytes.as_ptr(), dst, pos * st);
                }
                if pos + 1 < len {
                    std::ptr::copy_nonoverlapping(
                        src_bytes.as_ptr().add((pos + 1) * st),
                        dst.add(pos * st),
                        (len - 1 - pos) * st,
                    );
                }
            }
        }
        ctx.vec_tmp[0] = removed_val;
        return push_vec(
            ctx,
            JitVec {
                elem_slots: 1,
                elem_shape_id: u32::MAX,
                max_len,
                capacity: cap,
                data: VecStorage::PackedOwned {
                    buf,
                    elem_len: len - 1,
                    stride,
                    signed,
                },
            },
        );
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
            match v.data {
                VecStorage::Owned(mut d) | VecStorage::PackedOwned { buf: mut d, .. } => {
                    if d.capacity() > 0 && d.capacity() <= 256 {
                        d.clear();
                        spare = Some(d);
                        break;
                    }
                }
                _ => {}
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
            _ => unreachable!(),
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
