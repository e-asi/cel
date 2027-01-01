//! Managed `Binary` (`CowBinary`: inline small-bytes up to 64 bytes, or `Arc<Vec<u8>>` + `(start, end)` sub-binary view)
//! runtime helpers for Tier 1 Cranelift JIT.
//!
//! - Small binaries (<= 64 bytes, including 8-byte keys/values, SHA-256/512 digests, and short frames) stay inline with zero heap allocation.
//! - `binary:slice` and `rest/binary` pattern matching are O(1) zero-copy sub-binary views.
//! - `clone(bin)` is an O(1) inline copy or `Arc::clone` with zero byte copy.
//! - `binary:push` / `binary:push_pair` append in-place in O(1) when inline or exclusively owned.

use std::cell::UnsafeCell;
use std::ops::Deref;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use celc_mir::sum_layout::max_heap_bytes;

#[derive(Debug)]
struct SharedInner {
    buf: UnsafeCell<Vec<u8>>,
    pinned: AtomicBool,
}

/// Thread-safe handle for copy-on-write byte buffers owned by a single active
/// (possibly suspended and work-stolen) JIT invocation. Views never escape a
/// single `JitContext` concurrently across threads; `Arc` ensures atomic
/// reference counting when a suspended invocation migrates between workers.
#[derive(Clone, Debug)]
pub(crate) struct SharedBytes(Arc<SharedInner>);

// SAFETY: A `JitContext` (and every `CowBinary` inside it) is exclusively owned
// by one worker thread at a time; migrating it between workers transfers sole
// ownership of all handles sharing `SharedBytes`.
unsafe impl Send for SharedBytes {}

impl SharedBytes {
    #[inline]
    #[allow(clippy::arc_with_non_send_sync)]
    fn new(bytes: Vec<u8>) -> Self {
        Self(Arc::new(SharedInner {
            buf: UnsafeCell::new(bytes),
            pinned: AtomicBool::new(false),
        }))
    }
    #[inline]
    fn get(&self) -> *mut Vec<u8> {
        self.0.buf.get()
    }
    #[inline]
    fn strong_count(&self) -> usize {
        Arc::strong_count(&self.0)
    }
    #[inline]
    fn as_ptr(&self) -> *const SharedInner {
        Arc::as_ptr(&self.0)
    }
    #[inline]
    fn is_pinned(&self) -> bool {
        self.0.pinned.load(Ordering::Acquire)
    }
    #[inline]
    fn mark_pinned(&self) {
        self.0.pinned.store(true, Ordering::Release);
    }
}

struct PinnedSharedSlice {
    inner: Arc<SharedInner>,
    start: usize,
    end: usize,
}

unsafe impl Send for PinnedSharedSlice {}
unsafe impl Sync for PinnedSharedSlice {}

impl AsRef<[u8]> for PinnedSharedSlice {
    #[inline]
    fn as_ref(&self) -> &[u8] {
        unsafe { &(&*self.inner.buf.get())[self.start..self.end] }
    }
}

struct ExternalSubSlice {
    data: celc_mir::sum_layout::SharedBytes,
    start: usize,
    end: usize,
}

impl AsRef<[u8]> for ExternalSubSlice {
    #[inline]
    fn as_ref(&self) -> &[u8] {
        &self.data.as_slice()[self.start..self.end]
    }
}

struct ArcSubSlice {
    data: Arc<[u8]>,
    start: usize,
    end: usize,
}

impl AsRef<[u8]> for ArcSubSlice {
    #[inline]
    fn as_ref(&self) -> &[u8] {
        &self.data[self.start..self.end]
    }
}

use super::{JitContext, FAULT_BOUNDS, FAULT_INVALID_VALUE, FAULT_MEMORY};

pub(crate) const INLINE_BIN_CAP: usize = 38;

#[derive(Copy)]
#[repr(transparent)]
pub struct InlineBuf([std::mem::MaybeUninit<u8>; INLINE_BIN_CAP]);

impl Clone for InlineBuf {
    #[inline(always)]
    fn clone(&self) -> Self {
        *self
    }
}

impl InlineBuf {
    #[inline(always)]
    pub const fn uninit() -> Self {
        Self([std::mem::MaybeUninit::uninit(); INLINE_BIN_CAP])
    }

    #[inline(always)]
    pub fn from_slice(bytes: &[u8]) -> Self {
        debug_assert!(bytes.len() <= INLINE_BIN_CAP);
        let mut b = Self::uninit();
        unsafe {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), b.as_mut_ptr(), bytes.len());
        }
        b
    }

    #[inline(always)]
    pub fn from_word_bytes(word_bytes: [u8; 8]) -> Self {
        let mut b = Self::uninit();
        unsafe {
            std::ptr::copy_nonoverlapping(word_bytes.as_ptr(), b.as_mut_ptr(), 8);
        }
        b
    }

    #[inline(always)]
    pub fn from_u64_unaligned(word: u64) -> Self {
        let mut b = Self::uninit();
        unsafe {
            (b.as_mut_ptr() as *mut u64).write_unaligned(word);
        }
        b
    }

    #[inline(always)]
    pub fn as_ptr(&self) -> *const u8 {
        self.0.as_ptr() as *const u8
    }

    #[inline(always)]
    pub fn as_mut_ptr(&mut self) -> *mut u8 {
        self.0.as_mut_ptr() as *mut u8
    }

    /// # Safety
    /// Caller must ensure `0..len` has been initialized and `len <= INLINE_BIN_CAP`.
    #[inline(always)]
    pub unsafe fn as_slice(&self, len: usize) -> &[u8] {
        debug_assert!(len <= INLINE_BIN_CAP);
        unsafe { std::slice::from_raw_parts(self.as_ptr(), len) }
    }

    #[inline(always)]
    pub fn write_at(&mut self, offset: usize, src: &[u8]) {
        assert!(offset + src.len() <= INLINE_BIN_CAP);
        unsafe {
            std::ptr::copy_nonoverlapping(src.as_ptr(), self.as_mut_ptr().add(offset), src.len());
        }
    }

    #[inline(always)]
    pub fn write_byte(&mut self, idx: usize, byte: u8) {
        assert!(idx < INLINE_BIN_CAP);
        self.0[idx].write(byte);
    }

    /// # Safety
    /// Caller must ensure `0..end` is initialized and `start <= end <= INLINE_BIN_CAP`.
    #[inline(always)]
    pub unsafe fn copy_within_to_zero(&mut self, start: usize, end: usize) {
        let sub_len = end - start;
        if start != 0 && sub_len != 0 {
            unsafe {
                std::ptr::copy(self.as_ptr().add(start), self.as_mut_ptr(), sub_len);
            }
        }
    }
}

pub enum CowBinary {
    Inline {
        len: u8,
        buf: InlineBuf,
    },
    Shared {
        // Only the active single-threaded JIT invocation holds these views.
        // Slices [start..end] are immutable forever; appends only extend past
        // vec.len() when end == vec.len() and !data.is_pinned(), returning a new handle.
        data: SharedBytes,
        start: usize,
        end: usize,
    },
    /// Immutable sub-slice into a `SharedBytes` buffer pinned in `JitContext::pinned_binary_buffers`.
    /// Zero refcount churn on clone/slice; never mutated in-place (its `binary_caps` is always 0).
    PinnedSlice {
        ptr: *const u8,
        len: usize,
    },
    /// Zero-copy view of an immutable `celc_mir::sum_layout::SharedBytes` passed across
    /// Actor/host boundaries without copying large payloads.
    External {
        data: celc_mir::sum_layout::SharedBytes,
        start: usize,
        end: usize,
    },
    /// Zero-copy view of an immutable `Arc<[u8]>` (e.g. `cel_table::SmallBytes::Heap`)
    /// returned from shared tables without allocating or copying payload bytes.
    ArcSlice {
        data: Arc<[u8]>,
        start: usize,
        end: usize,
    },
}

// SAFETY: `PinnedSlice` pointers refer exclusively to immutable buffers kept alive by
// `JitContext::pinned_binary_buffers`, which moves together with `JitContext::binaries`.
unsafe impl Send for CowBinary {}

impl Clone for CowBinary {
    #[inline]
    fn clone(&self) -> Self {
        match self {
            Self::Inline { len, buf } => {
                let n = *len as usize;
                Self::Inline {
                    len: *len,
                    buf: InlineBuf::from_slice(unsafe { buf.as_slice(n) }),
                }
            }
            Self::Shared { data, start, end } => Self::Shared {
                data: data.clone(),
                start: *start,
                end: *end,
            },
            Self::PinnedSlice { ptr, len } => Self::PinnedSlice { ptr: *ptr, len: *len },
            Self::External { data, start, end } => Self::External {
                data: data.clone(),
                start: *start,
                end: *end,
            },
            Self::ArcSlice { data, start, end } => Self::ArcSlice {
                data: Arc::clone(data),
                start: *start,
                end: *end,
            },
        }
    }
}

impl std::fmt::Debug for CowBinary {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Inline { len, buf } => f
                .debug_struct("Inline")
                .field("len", len)
                .field("bytes", &unsafe { buf.as_slice(*len as usize) })
                .finish(),
            Self::Shared { start, end, .. } => f
                .debug_struct("Shared")
                .field("start", start)
                .field("end", end)
                .finish(),
            Self::PinnedSlice { ptr, len } => f
                .debug_struct("PinnedSlice")
                .field("ptr", ptr)
                .field("len", len)
                .finish(),
            Self::External { start, end, .. } => f
                .debug_struct("External")
                .field("start", start)
                .field("end", end)
                .finish(),
            Self::ArcSlice { start, end, .. } => f
                .debug_struct("ArcSlice")
                .field("start", start)
                .field("end", end)
                .finish(),
        }
    }
}

impl CowBinary {
    #[inline]
    pub fn empty() -> Self {
        Self::Inline { len: 0, buf: InlineBuf::uninit() }
    }

    #[inline]
    pub fn from_slice(bytes: &[u8]) -> Self {
        if bytes.len() <= INLINE_BIN_CAP {
            Self::Inline {
                len: bytes.len() as u8,
                buf: InlineBuf::from_slice(bytes),
            }
        } else {
            Self::from_vec(bytes.to_vec())
        }
    }

    #[inline]
    pub fn from_vec(bytes: Vec<u8>) -> Self {
        if bytes.len() <= INLINE_BIN_CAP {
            Self::Inline {
                len: bytes.len() as u8,
                buf: InlineBuf::from_slice(&bytes),
            }
        } else {
            let end = bytes.len();
            Self::Shared { data: SharedBytes::new(bytes), start: 0, end }
        }
    }

    #[inline]
    pub fn from_shared(bytes: &celc_mir::sum_layout::SharedBytes) -> Self {
        let slice = bytes.as_slice();
        if slice.len() <= INLINE_BIN_CAP {
            Self::Inline {
                len: slice.len() as u8,
                buf: InlineBuf::from_slice(slice),
            }
        } else {
            Self::External {
                data: bytes.clone(),
                start: 0,
                end: slice.len(),
            }
        }
    }

    #[inline]
    pub fn from_owned_shared(bytes: celc_mir::sum_layout::SharedBytes) -> Self {
        let len = bytes.len();
        if len <= INLINE_BIN_CAP {
            Self::Inline {
                len: len as u8,
                buf: InlineBuf::from_slice(bytes.as_slice()),
            }
        } else {
            Self::External {
                data: bytes,
                start: 0,
                end: len,
            }
        }
    }

    #[inline]
    pub fn to_shared_bytes(&self) -> celc_mir::sum_layout::SharedBytes {
        let len = self.len();
        if len == 0 {
            return celc_mir::sum_layout::SharedBytes::new();
        }
        if len <= INLINE_BIN_CAP {
            return celc_mir::sum_layout::SharedBytes::from_slice_pooled(self.as_slice());
        }
        match self {
            Self::Shared { data, start, end } => {
                data.mark_pinned();
                celc_mir::sum_layout::SharedBytes::from_owner(PinnedSharedSlice {
                    inner: Arc::clone(&data.0),
                    start: *start,
                    end: *end,
                })
            }
            Self::External { data, start, end } => {
                if *start == 0 && *end == data.len() {
                    data.clone()
                } else {
                    celc_mir::sum_layout::SharedBytes::from_owner(ExternalSubSlice {
                        data: data.clone(),
                        start: *start,
                        end: *end,
                    })
                }
            }
            Self::ArcSlice { data, start, end } => {
                if *start == 0 && *end == data.len() {
                    celc_mir::sum_layout::SharedBytes::from(Arc::clone(data))
                } else {
                    celc_mir::sum_layout::SharedBytes::from_owner(ArcSubSlice {
                        data: Arc::clone(data),
                        start: *start,
                        end: *end,
                    })
                }
            }
            _ => celc_mir::sum_layout::SharedBytes::from_slice_pooled(self.as_slice()),
        }
    }

    #[inline]
    pub fn as_slice(&self) -> &[u8] {
        match self {
            Self::Inline { len, buf } => unsafe { buf.as_slice(*len as usize) },
            Self::Shared { data, start, end } => unsafe { &(&*data.get())[*start..*end] },
            Self::PinnedSlice { ptr, len } => {
                if *len == 0 {
                    &[]
                } else {
                    unsafe { std::slice::from_raw_parts(*ptr, *len) }
                }
            }
            Self::External { data, start, end } => &data.as_slice()[*start..*end],
            Self::ArcSlice { data, start, end } => &data[*start..*end],
        }
    }

    #[inline]
    pub fn len(&self) -> usize {
        match self {
            Self::Inline { len, .. } => *len as usize,
            Self::Shared { start, end, .. } => end - start,
            Self::PinnedSlice { len, .. } => *len,
            Self::External { start, end, .. } => end - start,
            Self::ArcSlice { start, end, .. } => end - start,
        }
    }

    #[inline]
    #[allow(dead_code)]
    pub fn capacity(&self) -> usize {
        match self {
            Self::Inline { .. } => INLINE_BIN_CAP,
            Self::Shared { data, .. } => unsafe { (&*data.get()).capacity() },
            Self::PinnedSlice { len, .. } => *len,
            Self::External { start, end, .. } => end - start,
            Self::ArcSlice { start, end, .. } => end - start,
        }
    }

    #[inline]
    pub fn slice_view(&self, start: usize, end: usize) -> Option<Self> {
        if start > end || end > self.len() {
            return None;
        }
        let sub_len = end - start;
        if let Self::PinnedSlice { ptr, .. } = self {
            let sub_ptr = if sub_len == 0 { *ptr } else { unsafe { ptr.add(start) } };
            return Some(Self::PinnedSlice { ptr: sub_ptr, len: sub_len });
        }
        if sub_len <= INLINE_BIN_CAP {
            let buf = InlineBuf::from_slice(&self.as_slice()[start..end]);
            return Some(Self::Inline { len: sub_len as u8, buf });
        }
        match self {
            Self::Inline { .. } => unreachable!("sub_len > INLINE_BIN_CAP"),
            Self::PinnedSlice { .. } => unreachable!(),
            Self::Shared { data, start: base, .. } => Some(Self::Shared {
                data: data.clone(),
                start: *base + start,
                end: *base + end,
            }),
            Self::External { data, start: base, .. } => Some(Self::External {
                data: data.clone(),
                start: *base + start,
                end: *base + end,
            }),
            Self::ArcSlice { data, start: base, .. } => Some(Self::ArcSlice {
                data: Arc::clone(data),
                start: *base + start,
                end: *base + end,
            }),
        }
    }

    #[inline]
    #[allow(dead_code)]
    pub fn to_vec(&self) -> Vec<u8> {
        self.as_slice().to_vec()
    }
}

impl Deref for CowBinary {
    type Target = [u8];
    #[inline]
    fn deref(&self) -> &[u8] {
        self.as_slice()
    }
}

const BIN_CHUNK_SHIFT: usize = 10;
const BIN_CHUNK_SIZE: usize = 1 << BIN_CHUNK_SHIFT;
const BIN_CHUNK_MASK: usize = BIN_CHUNK_SIZE - 1;
const BIN_HEAD_CAPS: [usize; 6] = [1, 3, 12, 48, 192, 768];
const BIN_HEAD_TOTALS: [usize; 7] = [0, 1, 4, 16, 64, 256, 1024];

#[inline(always)]
const fn bin_chunk_cap(chunk_idx: usize) -> usize {
    if chunk_idx < 6 {
        BIN_HEAD_CAPS[chunk_idx]
    } else {
        BIN_CHUNK_SIZE
    }
}

#[inline(always)]
const fn bin_locate(idx: usize) -> (usize, usize) {
    if idx == 0 {
        (0, 0)
    } else if idx < BIN_CHUNK_SIZE {
        let bit_len = (63 - (idx as u64).leading_zeros()) as usize;
        let p = bit_len >> 1;
        let base = 1usize << (p << 1);
        (p + 1, idx - base)
    } else {
        ((idx >> BIN_CHUNK_SHIFT) + 5, idx & BIN_CHUNK_MASK)
    }
}

#[inline(always)]
const fn bin_chunks_needed(target_len: usize) -> usize {
    if target_len == 0 {
        0
    } else {
        let (c, _) = bin_locate(target_len - 1);
        c + 1
    }
}

/// Segmented arena for `CowBinary` values with stable element addresses and
/// exponential small-actor startup (`4 -> 16 -> 64 -> 256 -> 1024 -> +1024...`).
/// Every sub-chunk is allocated at its exact permanent capacity and never
/// reallocates, so `CowBinary::Inline` addresses in `JitContext::binary_headers`
/// remain valid across growth while a 1-Binary actor uses only 4 slots (~160 B).
#[derive(Default)]
pub struct BinaryPool {
    chunks: Vec<Vec<CowBinary>>,
    pub(in crate::cranelift_jit) len: usize,
}

impl BinaryPool {
    #[inline]
    pub const fn new() -> Self {
        Self { chunks: Vec::new(), len: 0 }
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.len
    }

    #[inline]
    pub fn capacity(&self) -> usize {
        let n = self.chunks.len();
        if n <= 6 {
            BIN_HEAD_TOTALS[n]
        } else {
            BIN_CHUNK_SIZE + ((n - 6) << BIN_CHUNK_SHIFT)
        }
    }

    #[inline]
    pub fn get(&self, idx: usize) -> Option<&CowBinary> {
        if idx >= self.len {
            return None;
        }
        let (c, off) = bin_locate(idx);
        Some(&self.chunks[c][off])
    }

    #[inline]
    pub fn get_mut(&mut self, idx: usize) -> Option<&mut CowBinary> {
        if idx >= self.len {
            return None;
        }
        let (c, off) = bin_locate(idx);
        Some(&mut self.chunks[c][off])
    }

    #[inline]
    pub fn push(&mut self, value: CowBinary) {
        let (c, _) = bin_locate(self.len);
        while self.chunks.len() <= c {
            let next_c = self.chunks.len();
            let ccap = self.chunks.capacity();
            if next_c == ccap && ccap < 4 {
                let _ = self.chunks.try_reserve_exact(ccap.max(1));
            }
            self.chunks.push(Vec::with_capacity(bin_chunk_cap(next_c)));
        }
        self.chunks[c].push(value);
        self.len += 1;
    }

    /// # Safety
    /// Caller must ensure `self.len < self.capacity()`.
    #[inline(always)]
    pub unsafe fn push_unchecked_ptr(&mut self, value: CowBinary) -> *const CowBinary {
        let id = self.len;
        let (c, off) = bin_locate(id);
        let chunk = self.chunks.get_unchecked_mut(c);
        let slot = chunk.as_mut_ptr().add(off);
        slot.write(value);
        chunk.set_len(off + 1);
        self.len = id + 1;
        slot
    }

    /// Truncate logical length to `new_len` while retaining allocated chunk
    /// capacities so subsequent pushes reuse hot L2/L3 memory without reallocating.
    pub fn truncate(&mut self, new_len: usize) {
        if new_len >= self.len {
            return;
        }
        let (end_chunk, _) = bin_locate(self.len - 1);
        if new_len == 0 {
            for chunk in &mut self.chunks[..=end_chunk] {
                chunk.clear();
            }
            self.len = 0;
            return;
        }
        let (last_live_chunk, last_live_off) = bin_locate(new_len - 1);
        self.chunks[last_live_chunk].truncate(last_live_off + 1);
        for chunk in &mut self.chunks[last_live_chunk + 1..=end_chunk] {
            chunk.clear();
        }
        self.len = new_len;
    }

    pub fn try_reserve(&mut self, extra: usize) -> Result<(), std::collections::TryReserveError> {
        let target = self.len.saturating_add(extra);
        let need_chunks = bin_chunks_needed(target);
        if need_chunks > self.chunks.len() {
            let add_chunks = need_chunks - self.chunks.len();
            if self.chunks.capacity() < 4 && need_chunks <= 4 {
                if need_chunks > self.chunks.capacity() {
                    let want = need_chunks.next_power_of_two() - self.chunks.len();
                    self.chunks.try_reserve_exact(want)?;
                }
            } else {
                self.chunks.try_reserve(add_chunks)?;
            }
            while self.chunks.len() < need_chunks {
                let cap = bin_chunk_cap(self.chunks.len());
                let mut v = Vec::new();
                v.try_reserve_exact(cap)?;
                self.chunks.push(v);
            }
        }
        Ok(())
    }

    pub fn reserve(&mut self, extra: usize) {
        let target = self.len.saturating_add(extra);
        let need_chunks = bin_chunks_needed(target);
        if need_chunks > self.chunks.len() {
            self.chunks.reserve(need_chunks - self.chunks.len());
            while self.chunks.len() < need_chunks {
                let cap = bin_chunk_cap(self.chunks.len());
                self.chunks.push(Vec::with_capacity(cap));
            }
        }
    }

    pub fn clear(&mut self) {
        let used_chunks = bin_chunks_needed(self.len);
        for chunk in self.chunks.iter_mut().take(used_chunks) {
            chunk.clear();
        }
        self.len = 0;
    }

    #[inline]
    pub fn iter(&self) -> impl Iterator<Item = &CowBinary> {
        self.chunks.iter().flat_map(|c| c.iter())
    }
}

impl std::ops::Index<usize> for BinaryPool {
    type Output = CowBinary;
    #[inline]
    fn index(&self, idx: usize) -> &Self::Output {
        let (c, off) = bin_locate(idx);
        &self.chunks[c][off]
    }
}

impl std::ops::IndexMut<usize> for BinaryPool {
    #[inline]
    fn index_mut(&mut self, idx: usize) -> &mut Self::Output {
        let (c, off) = bin_locate(idx);
        &mut self.chunks[c][off]
    }
}
#[inline]
fn check_alloc(ctx: &mut JitContext, extra_bytes: usize) -> bool {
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

#[inline]
fn try_alloc_vec(ctx: &mut JitContext, cap: usize) -> Option<Vec<u8>> {
    if !check_alloc(ctx, cap) {
        return None;
    }
    let mut owned = Vec::new();
    if owned.try_reserve(cap).is_err() {
        ctx.heap_bytes = ctx.heap_bytes.saturating_sub(cap);
        ctx.fault = FAULT_MEMORY;
        return None;
    }
    Some(owned)
}

#[inline]
fn try_reserve_checked(ctx: &mut JitContext, vec: &mut Vec<u8>, extra: usize, charged: usize) -> bool {
    if vec.try_reserve(extra).is_err() {
        ctx.heap_bytes = ctx.heap_bytes.saturating_sub(charged);
        ctx.fault = FAULT_MEMORY;
        return false;
    }
    true
}

#[inline]
pub(super) fn binary_slice_headers(headers: &[super::vec::VecHeader<u8>], idx: usize) -> Option<&[u8]> {
    let hdr = headers.get(idx)?;
    if hdr.len == 0 {
        return Some(&[]);
    }
    Some(unsafe { std::slice::from_raw_parts(hdr.ptr, hdr.len as usize) })
}

#[inline]
pub(super) fn binary_slice<'a>(ctx: &'a JitContext, idx: usize) -> Option<&'a [u8]> {
    binary_slice_headers(&ctx.binary_headers, idx)
}

#[inline]
fn compute_write_cap(view: &CowBinary) -> u64 {
    match view {
        CowBinary::Inline { .. } => INLINE_BIN_CAP as u64,
        CowBinary::Shared { data, start, end }
            if *start == 0 && data.strong_count() == 1 && !data.is_pinned() =>
        {
            let vec = unsafe { &*data.get() };
            if vec.len() == *end {
                vec.capacity().min(max_heap_bytes()) as u64
            } else {
                0
            }
        }
        _ => 0,
    }
}

#[inline]
pub(super) fn sync_binary_len(ctx: &mut JitContext, idx: usize) {
    let Some(&cap) = ctx.binary_caps.get(idx) else { return; };
    if cap == 0 {
        return;
    }
    let hdr_len = ctx.binary_headers[idx].len as usize;
    match ctx.binaries.get_mut(idx) {
        Some(CowBinary::Inline { len, .. }) => {
            if (*len as usize) != hdr_len {
                if hdr_len <= INLINE_BIN_CAP {
                    *len = hdr_len as u8;
                } else {
                    ctx.fault = FAULT_INVALID_VALUE;
                }
            }
            return;
        }
        _ => {}
    }
    if let Some(CowBinary::Shared { data, start, end }) = ctx.binaries.get_mut(idx) {
        if *start == 0 && *end != hdr_len {
            if data.strong_count() != 1 || data.is_pinned() {
                debug_assert!(false, "sync_binary_len called on shared or pinned binary");
                ctx.fault = FAULT_INVALID_VALUE;
                return;
            }
            let vec = unsafe { &mut *data.get() };
            debug_assert!(hdr_len <= vec.capacity());
            if hdr_len <= vec.capacity() {
                unsafe { vec.set_len(hdr_len); }
                *end = hdr_len;
            } else {
                ctx.fault = FAULT_INVALID_VALUE;
            }
        }
    }
}

#[inline(always)]
fn note_writable_bin(ctx: &mut JitContext, idx: usize, wcap: u64) {
    if wcap != 0 && idx < ctx.first_writable_bin {
        ctx.first_writable_bin = idx;
    }
}

#[inline]
pub(super) fn sync_all_binary_lens(ctx: &mut JitContext) {
    if !ctx.bins_len_dirty {
        return;
    }
    let len = ctx.binary_caps.len();
    let start = ctx.first_writable_bin.min(len);
    for idx in start..len {
        if ctx.binary_caps[idx] != 0 {
            sync_binary_len(ctx, idx);
        }
    }
    ctx.bins_len_dirty = false;
}

pub(super) fn compact_binaries(
    ctx: &mut JitContext,
    remap: &[u32],
    new_len: usize,
    shrink: bool,
) -> usize {
    sync_all_binary_lens(ctx);
    ctx.scratch_bin_handles = [u64::MAX, u64::MAX];
    ctx.io_read_bin_slots = [None; 4];
    if new_len == 0 {
        ctx.binaries = BinaryPool::new();
        ctx.binary_headers.clear();
        ctx.binary_caps.clear();
        if shrink || ctx.binary_headers.capacity() > 64 {
            ctx.binary_headers.shrink_to(0);
            ctx.binary_caps.shrink_to(0);
        }
        ctx.pinned_binary_buffers.clear();
        ctx.binary_headers_ptr = ctx.binary_headers.as_ptr();
        ctx.binary_caps_ptr = ctx.binary_caps.as_ptr();
        ctx.first_writable_bin = usize::MAX;
        return 0;
    }
    let detach_pinned = !ctx.pinned_binary_buffers.is_empty();
    let mut ordered: Vec<Option<CowBinary>> = (0..new_len).map(|_| None).collect();
    for (old_idx, &dst) in remap.iter().enumerate() {
        if dst != u32::MAX {
            if let Some(b) = ctx.binaries.get(old_idx) {
                let kept = match b {
                    CowBinary::PinnedSlice { .. } if detach_pinned => {
                        CowBinary::from_slice(b.as_slice())
                    }
                    other => other.clone(),
                };
                ordered[dst as usize] = Some(kept);
            }
        }
    }
    ctx.pinned_binary_buffers.clear();
    if shrink {
        ctx.pinned_binary_buffers.shrink_to_fit();
    }
    let mut new_pool = BinaryPool::new();
    if new_len > 0 {
        new_pool.reserve(new_len);
        if shrink {
            new_pool.chunks.shrink_to_fit();
        }
    }
    let mut new_hdrs = Vec::with_capacity(new_len);
    let mut new_caps = Vec::with_capacity(new_len);
    let mut live_bytes = 0usize;
    for (idx, opt) in ordered.into_iter().enumerate() {
        let view = opt.expect("mapped live binary slot");
        let wcap = compute_write_cap(&view);
        live_bytes = live_bytes.saturating_add(view.len());
        new_pool.push(view);
        let slice = new_pool[idx].as_slice();
        new_hdrs.push(super::vec::VecHeader {
            ptr: slice.as_ptr(),
            len: slice.len() as u64,
        });
        new_caps.push(wcap);
    }
    ctx.first_writable_bin = new_caps.iter().position(|&c| c != 0).unwrap_or(usize::MAX);
    ctx.binaries = new_pool;
    ctx.binary_headers = new_hdrs;
    ctx.binary_caps = new_caps;
    ctx.binary_headers_ptr = ctx.binary_headers.as_ptr();
    ctx.binary_caps_ptr = ctx.binary_caps.as_ptr();
    live_bytes
}

#[inline]
pub(in crate::cranelift_jit) fn invalidate_binary_cap(ctx: &mut JitContext, idx: usize) {
    sync_binary_len(ctx, idx);
    if let Some(cap) = ctx.binary_caps.get_mut(idx) {
        *cap = 0;
    }
}

#[inline]
pub(super) fn export_shared_bytes(
    ctx: &mut JitContext,
    idx: usize,
) -> celc_mir::sum_layout::SharedBytes {
    invalidate_binary_cap(ctx, idx);
    ctx.binaries[idx].to_shared_bytes()
}

#[inline]
pub(super) fn refresh_shared_write_caps(ctx: &mut JitContext) {
    let len = ctx.binary_caps.len();
    let start = ctx.first_writable_bin;
    if start >= len {
        ctx.first_writable_bin = usize::MAX;
        return;
    }
    let mut next_first = usize::MAX;
    for idx in start..len {
        if ctx.binary_caps[idx] != 0 {
            let mut keep = true;
            if let Some(CowBinary::Shared { data, .. }) = ctx.binaries.get(idx) {
                if data.is_pinned() || data.strong_count() != 1 {
                    ctx.binary_caps[idx] = 0;
                    keep = false;
                }
            }
            if keep && next_first == usize::MAX {
                next_first = idx;
            }
        }
    }
    ctx.first_writable_bin = next_first;
}

#[inline]
pub(super) fn replace_view(ctx: &mut JitContext, slot: usize, view: CowBinary) {
    let wcap = compute_write_cap(&view);
    ctx.binaries[slot] = view;
    let slice = ctx.binaries[slot].as_slice();
    ctx.binary_headers[slot] = super::vec::VecHeader {
        ptr: slice.as_ptr(),
        len: slice.len() as u64,
    };
    ctx.binary_caps[slot] = wcap;
    note_writable_bin(ctx, slot, wcap);
}

#[inline]
pub(super) fn mount_empty_slot0_fast(ctx: &mut JitContext) {
    if ctx.binaries.len == 0
        && !ctx.binaries.chunks.is_empty()
        && ctx.binaries.chunks[0].is_empty()
        && ctx.binaries.chunks[0].capacity() >= 1
        && ctx.binary_headers.is_empty()
        && ctx.binary_headers.capacity() >= 1
        && ctx.binary_caps.is_empty()
        && ctx.binary_caps.capacity() >= 1
    {
        unsafe {
            let slot = ctx.binaries.push_unchecked_ptr(CowBinary::Inline {
                len: 0,
                buf: InlineBuf::uninit(),
            });
            let slice = (*slot).as_slice();
            let hptr = ctx.binary_headers.as_mut_ptr();
            hptr.write(super::vec::VecHeader {
                ptr: slice.as_ptr(),
                len: 0,
            });
            ctx.binary_headers.set_len(1);
            ctx.binary_headers_ptr = hptr;
            let cptr = ctx.binary_caps.as_mut_ptr();
            cptr.write(0);
            ctx.binary_caps.set_len(1);
            ctx.binary_caps_ptr = cptr;
        }
        return;
    }
    let _ = push_view(ctx, CowBinary::empty());
}

#[inline]
pub(super) fn push_view(ctx: &mut JitContext, view: CowBinary) -> Option<u64> {
    if !check_alloc(ctx, size_of::<super::vec::VecHeader<u8>>()) {
        return None;
    }
    let id = ctx.binaries.len();
    let wcap = compute_write_cap(&view);
    if id == ctx.binaries.capacity() && ctx.binaries.try_reserve(1).is_err() {
        ctx.fault = FAULT_MEMORY;
        return None;
    }
    ctx.binaries.push(view);
    let slice = ctx.binaries[id].as_slice();
    let hdr_len = ctx.binary_headers.len();
    let hdr_cap = ctx.binary_headers.capacity();
    let hdr_realloc = hdr_len == hdr_cap;
    if hdr_realloc && hdr_cap < 4 {
        let _ = ctx.binary_headers.try_reserve_exact(hdr_cap.max(1));
    }
    ctx.binary_headers.push(super::vec::VecHeader {
        ptr: slice.as_ptr(),
        len: slice.len() as u64,
    });
    if hdr_realloc || ctx.binary_headers_ptr.is_null() {
        ctx.binary_headers_ptr = ctx.binary_headers.as_ptr();
    }
    let cap_len = ctx.binary_caps.len();
    let cap_cap = ctx.binary_caps.capacity();
    let cap_realloc = cap_len == cap_cap;
    if cap_realloc && cap_cap < 4 {
        let _ = ctx.binary_caps.try_reserve_exact(cap_cap.max(1));
    }
    ctx.binary_caps.push(wcap);
    note_writable_bin(ctx, id, wcap);
    if cap_realloc || ctx.binary_caps_ptr.is_null() {
        ctx.binary_caps_ptr = ctx.binary_caps.as_ptr();
    }
    Some(id as u64)
}

#[inline]
pub(super) fn reserve_additional(ctx: &mut JitContext, extra: usize) {
    if extra == 0 {
        return;
    }
    let len = ctx.binaries.len();
    if len + extra > ctx.binaries.capacity() {
        ctx.binaries.reserve(extra);
    }
    if len + extra > ctx.binary_headers.capacity() {
        ctx.binary_headers.reserve(extra);
        ctx.binary_headers_ptr = ctx.binary_headers.as_ptr();
    }
    if len + extra > ctx.binary_caps.capacity() {
        ctx.binary_caps.reserve(extra);
        ctx.binary_caps_ptr = ctx.binary_caps.as_ptr();
    }
}

#[inline(always)]
pub(super) fn push_inline_8(ctx: &mut JitContext, word_bytes: [u8; 8]) -> Option<u64> {
    let view = CowBinary::Inline {
        len: 8,
        buf: InlineBuf::from_word_bytes(word_bytes),
    };
    let id = ctx.binaries.len();
    if id < ctx.binaries.capacity()
        && ctx.binary_headers.len() < ctx.binary_headers.capacity()
        && ctx.binary_caps.len() < ctx.binary_caps.capacity()
        && ctx.heap_cells_len == ctx.heap_pure_base_len
        && ctx.cons_bytes_len == ctx.cons_bytes_base
    {
        let next = ctx.heap_bytes.saturating_add(size_of::<super::vec::VecHeader<u8>>());
        if next > ctx.max_memory_bytes {
            ctx.fault = FAULT_MEMORY;
            return None;
        }
        ctx.heap_bytes = next;
        ctx.binaries.push(view);
        let ptr = match &ctx.binaries[id] {
            CowBinary::Inline { buf, .. } => buf.as_ptr(),
            _ => unreachable!(),
        };
        ctx.binary_headers.push(super::vec::VecHeader { ptr, len: 8 });
        ctx.binary_caps.push(INLINE_BIN_CAP as u64);
        note_writable_bin(ctx, id, INLINE_BIN_CAP as u64);
        return Some(id as u64);
    }
    push_view(ctx, view)
}

/// Pushes a slice when caller has already reserved `ctx.binaries` / `ctx.binary_headers`
/// and pre-checked `ctx.heap_bytes` for the header + any >23B payload.
#[inline(always)]
pub(super) fn push_slice_prechecked(ctx: &mut JitContext, bytes: &[u8]) -> u64 {
    let id = ctx.binaries.len();
    let len = bytes.len();
    if len <= INLINE_BIN_CAP {
        let view = CowBinary::Inline {
            len: len as u8,
            buf: InlineBuf::from_slice(bytes),
        };
        // SAFETY: caller called `reserve_additional`, so `id < ctx.binaries.capacity()`.
        let slot = unsafe { ctx.binaries.push_unchecked_ptr(view) };
        let ptr = match unsafe { &*slot } {
            CowBinary::Inline { buf, .. } => buf.as_ptr(),
            _ => unreachable!(),
        };
        ctx.binary_headers.push(super::vec::VecHeader { ptr, len: len as u64 });
        ctx.binary_caps.push(INLINE_BIN_CAP as u64);
        note_writable_bin(ctx, id, INLINE_BIN_CAP as u64);
        return id as u64;
    }
    let view = CowBinary::from_vec(bytes.to_vec());
    let wcap = compute_write_cap(&view);
    ctx.binaries.push(view);
    let slice = ctx.binaries[id].as_slice();
    ctx.binary_headers.push(super::vec::VecHeader {
        ptr: slice.as_ptr(),
        len: slice.len() as u64,
    });
    ctx.binary_caps.push(wcap);
    note_writable_bin(ctx, id, wcap);
    id as u64
}

pub(super) extern "C" fn jit_binary_mark(ctx: *mut JitContext) -> u64 {
    let ctx = unsafe { &mut *ctx };
    ctx.materialize_all_host_maps();
    let bin_len = ctx.binaries.len() as u64;
    let pinned_len = ctx.pinned_binary_buffers.len() as u64;
    if bin_len >= (1u64 << 44) || pinned_len >= (1u64 << 20) {
        return u64::MAX;
    }
    (bin_len << 20) | pinned_len
}

pub(super) extern "C" fn jit_vec_map_mark(ctx: *mut JitContext) -> u64 {
    let ctx = unsafe { &mut *ctx };
    ctx.materialize_all_host_maps();
    let vec_len = ctx.vecs.len() as u64;
    let map_len = ctx.maps.len() as u64;
    if vec_len >= (1u64 << 32) || map_len >= (1u64 << 32) {
        return u64::MAX;
    }
    (vec_len << 32) | map_len
}

pub(super) extern "C" fn jit_binary_rewind(ctx: *mut JitContext, bin_mark: u64, vm_mark: u64, saved_heap: u64) {
    let ctx = unsafe { &mut *ctx };
    let min_heap = (saved_heap as usize).min(ctx.heap_bytes);
    if bin_mark != u64::MAX {
        let saved_bin_len = (bin_mark >> 20) as usize;
        let saved_pinned_len = (bin_mark & 0xF_FFFF) as usize;
        let cur_len = ctx.binaries.len();
        if saved_bin_len < cur_len {
            ctx.peak_heap_bytes = ctx.peak_heap_bytes.max(ctx.heap_bytes);
            let freed_count = cur_len - saved_bin_len;
            let mut freed_bytes = freed_count.saturating_mul(size_of::<super::vec::VecHeader<u8>>());
            for idx in saved_bin_len..cur_len {
                if let Some(bin) = ctx.binaries.get(idx) {
                    match bin {
                        CowBinary::Shared { data, .. } if data.strong_count() == 1 => {
                            let cap = unsafe { (&*data.get()).capacity() };
                            freed_bytes = freed_bytes.saturating_add(cap);
                        }
                        _ => {}
                    }
                }
            }
            ctx.heap_bytes = ctx.heap_bytes.saturating_sub(freed_bytes);
            ctx.binaries.truncate(saved_bin_len);
            ctx.binary_headers.truncate(saved_bin_len);
            ctx.binary_caps.truncate(saved_bin_len);
            ctx.binary_headers_ptr = ctx.binary_headers.as_ptr();
            ctx.binary_caps_ptr = ctx.binary_caps.as_ptr();
            if ctx.first_writable_bin >= saved_bin_len {
                ctx.first_writable_bin = usize::MAX;
                ctx.bins_len_dirty = false;
            }
            let mut keep_pinned = saved_pinned_len;
            if keep_pinned < ctx.pinned_binary_buffers.len() {
                let mut freed_pinned = 0usize;
                let mut cursor = keep_pinned;
                while cursor < ctx.pinned_binary_buffers.len() {
                    let (referenced, unique_cap) = {
                        let buf = &ctx.pinned_binary_buffers[cursor];
                        let vec_ref = unsafe { &*buf.get() };
                        let base = vec_ref.as_ptr() as usize;
                        let end = base.saturating_add(vec_ref.len());
                        let is_ref = (0..saved_bin_len).any(|kidx| {
                            matches!(
                                ctx.binaries.get(kidx),
                                Some(CowBinary::PinnedSlice { ptr, len })
                                    if *len > 0 && (*ptr as usize) >= base && (*ptr as usize) < end
                            )
                        });
                        let cap = if !is_ref && buf.strong_count() == 1 {
                            vec_ref.capacity()
                        } else {
                            0
                        };
                        (is_ref, cap)
                    };
                    if referenced {
                        ctx.pinned_binary_buffers.swap(keep_pinned, cursor);
                        keep_pinned += 1;
                    } else {
                        freed_pinned = freed_pinned.saturating_add(unique_cap);
                    }
                    cursor += 1;
                }
                ctx.heap_bytes = ctx.heap_bytes.saturating_sub(freed_pinned);
                ctx.pinned_binary_buffers.truncate(keep_pinned);
            }
            for slot in &mut ctx.scratch_bin_handles {
                if *slot != u64::MAX && (*slot as usize) >= saved_bin_len {
                    *slot = u64::MAX;
                }
            }
            for slot in &mut ctx.io_read_bin_slots {
                if slot.is_some_and(|idx| idx >= saved_bin_len) {
                    *slot = None;
                }
            }
        }
    }
    if vm_mark != u64::MAX {
        let saved_vec_len = (vm_mark >> 32) as usize;
        let saved_map_len = (vm_mark & 0xFFFF_FFFF) as usize;
        // Preserve freshly cached scratch_vec_handle / scratch_vec_handle2 at the
        // head of the function's vec range so subsequent calls reuse the backing
        // buffer instead of allocating on every invocation.
        let mut keep_vec_len = saved_vec_len;
        if ctx.scratch_vec_handle != u64::MAX
            && (ctx.scratch_vec_handle as usize) == keep_vec_len
            && keep_vec_len < ctx.vecs.len()
        {
            keep_vec_len += 1;
        }
        if ctx.scratch_vec_handle2 != u64::MAX
            && (ctx.scratch_vec_handle2 as usize) == keep_vec_len
            && keep_vec_len < ctx.vecs.len()
        {
            keep_vec_len += 1;
        }
        if keep_vec_len < ctx.vecs.len() {
            ctx.peak_heap_bytes = ctx.peak_heap_bytes.max(ctx.heap_bytes);
            let mut freed_vec_bytes = 0usize;
            for v in &ctx.vecs[keep_vec_len..] {
                freed_vec_bytes = freed_vec_bytes
                    .saturating_add(v.data.owned_billed_bytes());
            }
            ctx.heap_bytes = ctx.heap_bytes.saturating_sub(freed_vec_bytes);
            ctx.vecs.truncate(keep_vec_len);
            ctx.vec_headers.truncate(keep_vec_len);
            ctx.vec_headers_ptr = ctx.vec_headers.as_ptr();
            if ctx.scratch_vec_handle != u64::MAX && (ctx.scratch_vec_handle as usize) >= keep_vec_len {
                ctx.scratch_vec_handle = u64::MAX;
            }
            if ctx.scratch_vec_handle2 != u64::MAX && (ctx.scratch_vec_handle2 as usize) >= keep_vec_len {
                ctx.scratch_vec_handle2 = u64::MAX;
            }
        }
        if saved_map_len < ctx.maps.len() {
            ctx.peak_heap_bytes = ctx.peak_heap_bytes.max(ctx.heap_bytes);
            while ctx.maps.len() > saved_map_len {
                if let Some(m) = ctx.maps.pop() {
                    if m.is_unique() {
                        ctx.heap_bytes = ctx.heap_bytes.saturating_sub(m.estimated_bytes());
                    }
                }
            }
            ctx.map_scalar_headers.truncate(saved_map_len);
            ctx.map_scalar_headers_ptr = ctx.map_scalar_headers.as_ptr();
        }
    }
    ctx.invalidate_lazy_host_vm_cells(ctx.host_cells_len);
    if ctx.heap_bytes < min_heap {
        ctx.heap_bytes = min_heap;
    }
}

/// Amortized loop back-edge arena rewind: only rewinds once temporary binary or
/// text handles allocated inside a scalar-carried loop grow past a small batch
/// threshold, keeping long-lived server loops at O(1) steady-state memory.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(in crate::cranelift_jit) struct LoopArenaMark8 {
    pub heap_bytes: u64,
    pub bin_len: u32,
    pub pinned_bin_len: u32,
    pub text_len: u32,
    pub vec_len: u32,
    pub map_len: u32,
    pub term_words_len: u32,
    pub json_len: u32,
    pub map_strings_len: u32,
    pub heap_cells_len: u32,
    pub heap_words_len: u32,
    pub cons_bytes_len: u32,
    pub host_cells_len: u32,
    pub _pad: u64,
}

const _: () = assert!(std::mem::size_of::<LoopArenaMark8>() == 64);

pub(super) extern "C" fn jit_loop_arena_mark8(ctx: *mut JitContext, mark_ptr: *mut LoopArenaMark8) {
    let ctx = unsafe { &mut *ctx };
    ctx.sync_pure_heap_bytes();
    ctx.sync_text_fast();
    if ctx.host_cells_len > 0 {
        super::host_heap::sync_host_cells_len(ctx);
    }
    ctx.materialize_all_host_maps();
    let mut pre_scratch_bytes = 0usize;
    if ctx.scratch_vec_handle != u64::MAX && (ctx.scratch_vec_handle as usize) < ctx.vecs.len() {
        pre_scratch_bytes = pre_scratch_bytes
            .saturating_add(ctx.vecs[ctx.scratch_vec_handle as usize].data.owned_billed_bytes());
    }
    if ctx.scratch_vec_handle2 != u64::MAX
        && ctx.scratch_vec_handle2 != ctx.scratch_vec_handle
        && (ctx.scratch_vec_handle2 as usize) < ctx.vecs.len()
    {
        pre_scratch_bytes = pre_scratch_bytes
            .saturating_add(ctx.vecs[ctx.scratch_vec_handle2 as usize].data.owned_billed_bytes());
    }
    let mark = LoopArenaMark8 {
        heap_bytes: ctx.heap_bytes as u64,
        bin_len: ctx.binaries.len() as u32,
        pinned_bin_len: ctx.pinned_binary_buffers.len() as u32,
        text_len: ctx.texts.len() as u32,
        vec_len: ctx.vecs.len() as u32,
        map_len: ctx.maps.len() as u32,
        term_words_len: ctx.term_nodes.len() as u32,
        json_len: ctx.jsons.len() as u32,
        map_strings_len: ctx.map_strings.len() as u32,
        heap_cells_len: ctx.heap_cells_len as u32,
        heap_words_len: ctx.heap_cell_words.len() as u32,
        cons_bytes_len: ctx.cons_bytes_len as u32,
        host_cells_len: ctx.host_cells_len as u32,
        _pad: pre_scratch_bytes as u64,
    };
    unsafe { mark_ptr.write(mark); }
}

/// P0-6: Rewind all 8 arenas (`binaries, texts, vecs, maps, term_nodes, jsons, map_strings, heap_cells/host_cells`)
/// and `ctx.heap_bytes` on non-escaping loop back-edges or function exits.
#[inline]
fn rewind_arena8_impl(ctx: &mut JitContext, mark_ptr: *mut LoopArenaMark8, preserve_scratch_vecs: bool) {
    let mut mark = unsafe { mark_ptr.read() };
    let saved_bin = mark.bin_len as usize;
    let saved_text = mark.text_len as usize;
    let saved_vec = mark.vec_len as usize;
    let saved_map = mark.map_len as usize;
    let saved_term = mark.term_words_len as usize;
    let saved_json = mark.json_len as usize;
    let saved_mstr = mark.map_strings_len as usize;
    let saved_hcells = u64::from(mark.heap_cells_len);
    let saved_hwords = mark.heap_words_len as usize;
    let saved_cons = u64::from(mark.cons_bytes_len);
    let saved_host = mark.host_cells_len as usize;

    if ctx.binaries.len() == saved_bin
        && ctx.texts.len() == saved_text
        && ctx.vecs.len() == saved_vec
        && ctx.maps.len() == saved_map
        && ctx.term_nodes.len() == saved_term
        && ctx.jsons.len() == saved_json
        && ctx.map_strings.len() == saved_mstr
        && ctx.heap_cells_len == saved_hcells
        && ctx.cons_bytes_len == saved_cons
        && ctx.host_cells_len == saved_host
    {
        return;
    }

    ctx.sync_pure_heap_bytes();
    ctx.peak_heap_bytes = ctx.peak_heap_bytes.max(ctx.heap_bytes);

    // 1. binaries + pinned_binary_buffers
    if saved_bin < ctx.binaries.len() {
        ctx.binaries.truncate(saved_bin);
        ctx.binary_headers.truncate(saved_bin);
        ctx.binary_caps.truncate(saved_bin);
        ctx.binary_headers_ptr = ctx.binary_headers.as_ptr();
        ctx.binary_caps_ptr = ctx.binary_caps.as_ptr();
        if ctx.first_writable_bin >= saved_bin {
            ctx.first_writable_bin = usize::MAX;
            ctx.bins_len_dirty = false;
        }
        for slot in &mut ctx.scratch_bin_handles {
            if *slot != u64::MAX && (*slot as usize) >= saved_bin {
                *slot = u64::MAX;
            }
        }
        for slot in &mut ctx.io_read_bin_slots {
            if slot.is_some_and(|idx| idx >= saved_bin) {
                *slot = None;
            }
        }
    }
    let mut keep_pinned = mark.pinned_bin_len as usize;
    if keep_pinned < ctx.pinned_binary_buffers.len() {
        let mut cursor = keep_pinned;
        while cursor < ctx.pinned_binary_buffers.len() {
            let referenced = {
                let vec_ref = unsafe { &*ctx.pinned_binary_buffers[cursor].get() };
                let base = vec_ref.as_ptr() as usize;
                let end = base.saturating_add(vec_ref.len());
                (0..saved_bin).any(|kidx| {
                    matches!(
                        ctx.binaries.get(kidx),
                        Some(CowBinary::PinnedSlice { ptr, len })
                            if *len > 0 && (*ptr as usize) >= base && (*ptr as usize) < end
                    )
                })
            };
            if referenced {
                ctx.pinned_binary_buffers.swap(keep_pinned, cursor);
                keep_pinned += 1;
            }
            cursor += 1;
        }
        ctx.pinned_binary_buffers.truncate(keep_pinned);
        if keep_pinned != mark.pinned_bin_len as usize {
            mark.pinned_bin_len = keep_pinned as u32;
            unsafe { mark_ptr.write(mark); }
        }
    }

    // 2. texts
    if saved_text < ctx.texts.len() {
        super::text::rewind_texts(ctx, saved_text);
    }

    // 3. vecs
    let mut keep_vec = saved_vec;
    if preserve_scratch_vecs {
        if ctx.scratch_vec_handle != u64::MAX
            && (ctx.scratch_vec_handle as usize) == keep_vec
            && keep_vec < ctx.vecs.len()
        {
            keep_vec += 1;
        }
        if ctx.scratch_vec_handle2 != u64::MAX
            && (ctx.scratch_vec_handle2 as usize) == keep_vec
            && keep_vec < ctx.vecs.len()
        {
            keep_vec += 1;
        }
    }
    if keep_vec < ctx.vecs.len() {
        ctx.vecs.truncate(keep_vec);
        ctx.vec_headers.truncate(keep_vec);
        ctx.vec_headers_ptr = ctx.vec_headers.as_ptr();
        if ctx.scratch_vec_handle != u64::MAX && (ctx.scratch_vec_handle as usize) >= keep_vec {
            ctx.scratch_vec_handle = u64::MAX;
        }
        if ctx.scratch_vec_handle2 != u64::MAX && (ctx.scratch_vec_handle2 as usize) >= keep_vec {
            ctx.scratch_vec_handle2 = u64::MAX;
        }
    }

    // 4. maps
    if saved_map < ctx.maps.len() {
        ctx.maps.truncate(saved_map);
        ctx.map_scalar_headers.truncate(saved_map);
        ctx.map_scalar_headers_ptr = ctx.map_scalar_headers.as_ptr();
    }

    // 5. term_nodes
    if saved_term < ctx.term_nodes.len() {
        ctx.term_nodes.truncate(saved_term);
        ctx.sync_term_nodes_view();
    }

    // 6. jsons
    if saved_json < ctx.jsons.len() {
        ctx.jsons.truncate(saved_json);
    }

    // 7. map_strings + string_key_cache + text_map_ords invalidation
    if saved_mstr < ctx.map_strings.len() {
        ctx.last_text_clone = (u32::MAX, u32::MAX);
        ctx.map_strings.truncate(saved_mstr);
        for slot in &mut ctx.string_key_cache {
            if let Some((_, interned)) = *slot {
                if (interned & super::map::CONST_MAP_KEY_BIT) == 0 && (interned as usize) >= saved_mstr {
                    *slot = None;
                }
            }
        }
        for slot in &mut ctx.text_map_ords {
            if *slot != u32::MAX && (*slot & 0x8000_0000) == 0 && (*slot as usize) >= saved_mstr {
                *slot = u32::MAX;
            }
        }
    }

    // 8a. heap_cells + cons_data + heap_cell_words
    if saved_hwords < ctx.heap_cell_words.len() {
        ctx.heap_cell_words.truncate(saved_hwords);
    }
    if saved_cons >= 16 && saved_cons < ctx.cons_bytes_len {
        ctx.cons_bytes_len = saved_cons;
        ctx.cons_bytes_base = saved_cons;
        let target_elems = (saved_cons >> 4) as usize;
        if target_elems < ctx.heap_cells.cons_data.len() {
            ctx.heap_cells.cons_data.truncate(target_elems);
        }
        if ctx.heap_cells.cons_data.capacity() > 0 {
            let phys_bytes = (ctx.heap_cells.cons_data.capacity() as u64) << 4;
            let mem_room = (ctx.max_memory_bytes.saturating_sub(mark.heap_bytes as usize).saturating_sub(65536) as u64) & !15u64;
            ctx.cons_bytes_cap = phys_bytes.min(saved_cons.saturating_add(mem_room));
        }
    }
    if saved_hcells < ctx.heap_cells_len {
        ctx.heap_cells_len = saved_hcells;
        ctx.heap_pure_prefix = ctx.heap_pure_prefix.min(saved_hcells);
        ctx.heap_pure_base_len = ctx.heap_pure_base_len.min(saved_hcells);
        if (saved_hcells as usize) < ctx.heap_cells.inline_data.len() {
            ctx.heap_cells.inline_data.truncate(saved_hcells as usize);
        }
        if (saved_hcells as usize) < ctx.heap_cells.meta.len() {
            ctx.heap_cells.meta.truncate(saved_hcells as usize);
        }
        if ctx.heap_pure_prefix == saved_hcells {
            let phys = ctx.heap_cells.inline_data.capacity().min(ctx.heap_cells.meta.capacity()) as u64;
            let mem_room = (ctx.max_memory_bytes.saturating_sub(mark.heap_bytes as usize).saturating_sub(65536) / 33) as u64;
            ctx.heap_pure_cap = phys.min(saved_hcells.saturating_add(mem_room));
        } else {
            ctx.heap_pure_cap = 0;
        }
    }

    // 8b. host_cells + host_vm_cells
    if saved_host < ctx.host_cells_len {
        ctx.host_cells_len = saved_host;
        if saved_host < ctx.host_cells.len() {
            ctx.host_cells.truncate(saved_host);
        }
        ctx.host_cells_ptr = ctx.host_cells.as_mut_ptr();
        if !ctx.host_vm_cells.is_empty() {
            ctx.host_vm_cells.retain(|&k, _| k < saved_host);
        }
    }
    ctx.invalidate_lazy_host_vm_cells(saved_host);

    if preserve_scratch_vecs {
        let mut post_scratch_bytes = 0usize;
        if ctx.scratch_vec_handle != u64::MAX && (ctx.scratch_vec_handle as usize) < ctx.vecs.len() {
            post_scratch_bytes = post_scratch_bytes
                .saturating_add(ctx.vecs[ctx.scratch_vec_handle as usize].data.owned_billed_bytes());
        }
        if ctx.scratch_vec_handle2 != u64::MAX
            && ctx.scratch_vec_handle2 != ctx.scratch_vec_handle
            && (ctx.scratch_vec_handle2 as usize) < ctx.vecs.len()
        {
            post_scratch_bytes = post_scratch_bytes
                .saturating_add(ctx.vecs[ctx.scratch_vec_handle2 as usize].data.owned_billed_bytes());
        }
        ctx.heap_bytes = (mark.heap_bytes as usize)
            .saturating_sub(mark._pad as usize)
            .saturating_add(post_scratch_bytes);
    } else {
        // Restore exact pre-iteration heap_bytes (delta = 0).
        ctx.heap_bytes = mark.heap_bytes as usize;
    }
}

pub(super) extern "C" fn jit_loop_arena_rewind8(ctx: *mut JitContext, mark_ptr: *mut LoopArenaMark8) {
    let ctx = unsafe { &mut *ctx };
    rewind_arena8_impl(ctx, mark_ptr, false);
}

pub(super) extern "C" fn jit_func_arena_rewind8(ctx: *mut JitContext, mark_ptr: *mut LoopArenaMark8) {
    let ctx = unsafe { &mut *ctx };
    rewind_arena8_impl(ctx, mark_ptr, true);
}

pub(super) extern "C" fn jit_loop_arena_rewind(
    ctx: *mut JitContext,
    bin_mark: u64,
    text_mark: u64,
    saved_heap: u64,
) {
    let ctx_ref = unsafe { &*ctx };
    let saved_bin_len = if bin_mark != u64::MAX { (bin_mark >> 20) as usize } else { usize::MAX };
    let saved_text_len = text_mark as usize;
    let bin_grown = ctx_ref.binaries.len().saturating_sub(saved_bin_len);
    let text_grown = ctx_ref.texts.len().saturating_sub(saved_text_len);
    if bin_grown < 32 && text_grown < 32 {
        return;
    }
    if bin_grown > 0 && bin_mark != u64::MAX {
        jit_binary_rewind(ctx, bin_mark, u64::MAX, saved_heap);
    }
    if text_grown > 0 {
        let ctx_mut = unsafe { &mut *ctx };
        super::text::rewind_texts(ctx_mut, saved_text_len);
    }
}

/// Pushes a `&cel_table::SmallBytes` when caller has already reserved `ctx.binaries` /
/// `ctx.binary_headers` / `ctx.binary_caps` and pre-checked `ctx.heap_bytes`.
/// For >23-byte heap values, shares the underlying `Arc<[u8]>` via `CowBinary::ArcSlice`
/// with zero heap allocation and zero byte copy.
#[inline]
pub(super) fn push_u64_pairs_prechecked<'a>(
    ctx: &mut JitContext,
    iter: impl Iterator<Item = &'a (u64, u64)>,
    pair_count: usize,
    data: &mut super::arena::ArenaVec<u64>,
) {
    if pair_count == 0 {
        return;
    }
    let extra = pair_count * 2;
    let base_id = ctx.binaries.len();
    let old_data_len = data.len();
    ctx.binary_caps.resize(base_id + extra, 0);
    unsafe {
        let mut hdr_ptr = ctx.binary_headers.as_mut_ptr().add(base_id);
        let mut out_ptr = data.as_mut_ptr().add(old_data_len);
        let mut cur_id = base_id as u64;
        for &(ek, ev) in iter {
            let kslot = ctx.binaries.push_unchecked_ptr(CowBinary::Inline {
                len: 8,
                buf: InlineBuf::from_u64_unaligned(ek),
            });
            let kptr = match &*kslot {
                CowBinary::Inline { buf, .. } => buf.as_ptr(),
                _ => std::hint::unreachable_unchecked(),
            };
            hdr_ptr.write(super::vec::VecHeader { ptr: kptr, len: 8 });
            out_ptr.write(cur_id);

            let vslot = ctx.binaries.push_unchecked_ptr(CowBinary::Inline {
                len: 8,
                buf: InlineBuf::from_u64_unaligned(ev),
            });
            let vptr = match &*vslot {
                CowBinary::Inline { buf, .. } => buf.as_ptr(),
                _ => std::hint::unreachable_unchecked(),
            };
            hdr_ptr.add(1).write(super::vec::VecHeader { ptr: vptr, len: 8 });
            out_ptr.add(1).write(cur_id + 1);

            hdr_ptr = hdr_ptr.add(2);
            out_ptr = out_ptr.add(2);
            cur_id += 2;
        }
        let written = (cur_id as usize) - base_id;
        ctx.binary_headers.set_len(base_id + written);
        data.set_len(old_data_len + written);
    }
}

#[inline(always)]
pub(super) fn push_small_bytes_ref_prechecked(
    ctx: &mut JitContext,
    bytes: &cel_table::SmallBytes,
) -> u64 {
    if let Some(arc) = bytes.as_heap_arc() {
        let len = arc.len();
        if len > INLINE_BIN_CAP {
            let id = ctx.binaries.len();
            let ptr = arc.as_ptr();
            ctx.binaries.push(CowBinary::ArcSlice {
                data: Arc::clone(arc),
                start: 0,
                end: len,
            });
            ctx.binary_headers.push(super::vec::VecHeader {
                ptr,
                len: len as u64,
            });
            ctx.binary_caps.push(0);
            return id as u64;
        }
    }
    push_slice_prechecked(ctx, bytes.as_slice())
}

#[inline]
pub(super) extern "C" fn jit_binary_pack_u64(
    ctx: *mut JitContext,
    word: u64,
    little: u8,
) -> u64 {
    let ctx = unsafe { &mut *ctx };
    let bytes = if little != 0 { word.to_le_bytes() } else { word.to_be_bytes() };
    push_inline_8(ctx, bytes).unwrap_or(0)
}

#[inline]
pub(super) extern "C" fn jit_binary_pack_u64_scratch(
    ctx: *mut JitContext,
    slot_idx: u8,
    word: u64,
    little: u8,
) -> u64 {
    let ctx = unsafe { &mut *ctx };
    let bytes = if little != 0 { word.to_le_bytes() } else { word.to_be_bytes() };
    let si = (slot_idx & 1) as usize;
    let existing = ctx.scratch_bin_handles[si];
    if existing != u64::MAX {
        if let Some(CowBinary::Inline { len, buf }) = ctx.binaries.get_mut(existing as usize) {
            buf.write_at(0, &bytes);
            *len = 8;
            ctx.binary_headers[existing as usize].len = 8;
            return existing;
        }
    }
    let h = push_inline_8(ctx, bytes).unwrap_or(0);
    if ctx.fault == 0 {
        ctx.scratch_bin_handles[si] = h;
    }
    h
}

pub(super) extern "C" fn jit_binary_from_const(
    ctx: *mut JitContext,
    const_id: u64,
) -> u64 {
    let ctx = unsafe { &mut *ctx };
    if ctx.const_bytes.is_null() {
        ctx.fault = FAULT_INVALID_VALUE;
        return 0;
    }
    let pool = unsafe { &*ctx.const_bytes };
    let Some(shared) = pool.get(const_id as usize) else {
        ctx.fault = FAULT_INVALID_VALUE;
        return 0;
    };
    let slice: &[u8] = shared.as_ref();
    if slice.len() <= INLINE_BIN_CAP {
        return push_inline_n(ctx, slice).unwrap_or(0);
    }
    let len = slice.len();
    push_view(ctx, CowBinary::ArcSlice {
        data: shared.clone(),
        start: 0,
        end: len,
    }).unwrap_or(0)
}

pub(super) extern "C" fn jit_binary_concat_const(
    ctx: *mut JitContext,
    left: u64,
    const_id: u64,
    moved: u8,
) -> u64 {
    let ctx = unsafe { &mut *ctx };
    if ctx.const_bytes.is_null() {
        ctx.fault = FAULT_INVALID_VALUE;
        return 0;
    }
    let pool = unsafe { &*ctx.const_bytes };
    let Some(shared) = pool.get(const_id as usize) else {
        ctx.fault = FAULT_INVALID_VALUE;
        return 0;
    };
    let tail: &[u8] = shared.as_ref();
    let l_idx = left as usize;
    if moved != 0 {
        if let Some(res) = try_append_bytes_in_place(ctx, l_idx, tail) {
            return res;
        }
    }
    append_bytes_persistent(ctx, l_idx, tail)
}

pub(super) extern "C" fn jit_fill_ephemeral_blob(
    ctx: *mut JitContext,
    slot_idx: u8,
    word: u64,
    little: u8,
    const_id: u64,
) -> *const u8 {
    let ctx = unsafe { &mut *ctx };
    if ctx.const_bytes.is_null() {
        ctx.fault = FAULT_INVALID_VALUE;
        return std::ptr::null();
    }
    let pool = unsafe { &*ctx.const_bytes };
    let Some(tail_entry) = pool.get(const_id as usize) else {
        ctx.fault = FAULT_INVALID_VALUE;
        return std::ptr::null();
    };
    let tail: &[u8] = tail_entry.as_ref();
    let total = 8 + tail.len();
    let buf = &mut ctx.ephemeral_blob_bufs[(slot_idx & 1) as usize];
    if buf.len() != total {
        buf.resize(total, 0);
        // Copy tail once when buffer size changes, or always copy tail if const_id varies
    }
    let wbytes = if little != 0 { word.to_le_bytes() } else { word.to_be_bytes() };
    unsafe {
        std::ptr::copy_nonoverlapping(wbytes.as_ptr(), buf.as_mut_ptr(), 8);
        std::ptr::copy_nonoverlapping(tail.as_ptr(), buf.as_mut_ptr().add(8), tail.len());
    }
    buf.as_ptr()
}

pub(super) extern "C" fn jit_binary_pack_u64_concat_const(
    ctx: *mut JitContext,
    word: u64,
    little: u8,
    const_id: u64,
) -> u64 {
    let ctx = unsafe { &mut *ctx };
    if ctx.const_bytes.is_null() {
        ctx.fault = FAULT_INVALID_VALUE;
        return 0;
    }
    let pool = unsafe { &*ctx.const_bytes };
    let Some(shared) = pool.get(const_id as usize) else {
        ctx.fault = FAULT_INVALID_VALUE;
        return 0;
    };
    let tail: &[u8] = shared.as_ref();
    let wbytes = if little != 0 { word.to_le_bytes() } else { word.to_be_bytes() };
    let Some(total) = 8usize.checked_add(tail.len()) else {
        ctx.fault = FAULT_INVALID_VALUE;
        return 0;
    };
    if total > max_heap_bytes() {
        ctx.fault = FAULT_INVALID_VALUE;
        return 0;
    }
    if total <= INLINE_BIN_CAP {
        let mut buf = InlineBuf::uninit();
        buf.write_at(0, &wbytes);
        buf.write_at(8, tail);
        return push_inline_buf(ctx, buf, total).unwrap_or(0);
    }
    let Some(mut owned) = try_alloc_vec(ctx, total) else {
        return 0;
    };
    owned.extend_from_slice(&wbytes);
    owned.extend_from_slice(tail);
    push_view(ctx, CowBinary::Shared {
        data: SharedBytes::new(owned),
        start: 0,
        end: total,
    }).unwrap_or(0)
}

#[inline]
pub(super) fn push_slice(ctx: &mut JitContext, bytes: &[u8]) -> Option<u64> {
    if bytes.len() <= INLINE_BIN_CAP {
        return push_inline_n(ctx, bytes);
    }
    push_view(ctx, CowBinary::from_slice(bytes))
}

#[inline]
pub(super) fn push_small_bytes(ctx: &mut JitContext, bytes: cel_table::SmallBytes) -> Option<u64> {
    match bytes.into_heap_arc() {
        Ok(arc) => {
            let len = arc.len();
            if len <= INLINE_BIN_CAP {
                push_slice(ctx, &arc)
            } else {
                push_view(ctx, CowBinary::ArcSlice { data: arc, start: 0, end: len })
            }
        }
        Err(inline) => push_slice(ctx, inline.as_slice()),
    }
}

#[inline]
pub(super) fn push_buffer(ctx: &mut JitContext, bytes: Vec<u8>) -> Option<u64> {
    push_view(ctx, CowBinary::from_vec(bytes))
}

pub(super) extern "C" fn jit_binary_new(ctx: *mut JitContext) -> u64 {
    let ctx = unsafe { &mut *ctx };
    push_view(ctx, CowBinary::empty()).unwrap_or(0)
}

#[inline]
fn pin_shared_binary(ctx: &mut JitContext, idx: usize) -> (*const u8, usize) {
    invalidate_binary_cap(ctx, idx);
    let (ptr, len) = match &ctx.binaries[idx] {
        CowBinary::Shared { data, start, end } => {
            if !data.is_pinned() {
                data.mark_pinned();
                ctx.pinned_binary_buffers.push(data.clone());
            }
            let base = unsafe { (&*data.get()).as_ptr() };
            let ptr = unsafe { base.add(*start) };
            (ptr, end - start)
        }
        _ => unreachable!(),
    };
    ctx.binaries[idx] = CowBinary::PinnedSlice { ptr, len };
    (ptr, len)
}

#[inline(always)]
fn push_pinned_slice(ctx: &mut JitContext, ptr: *const u8, len: usize) -> Option<u64> {
    let id = ctx.binaries.len();
    if id < ctx.binaries.capacity()
        && ctx.binary_headers.len() < ctx.binary_headers.capacity()
        && ctx.binary_caps.len() < ctx.binary_caps.capacity()
        && ctx.heap_cells_len == ctx.heap_pure_base_len
        && ctx.cons_bytes_len == ctx.cons_bytes_base
    {
        let next = ctx.heap_bytes.saturating_add(size_of::<super::vec::VecHeader<u8>>());
        if next > ctx.max_memory_bytes {
            ctx.fault = FAULT_MEMORY;
            return None;
        }
        ctx.heap_bytes = next;
        ctx.binaries.push(CowBinary::PinnedSlice { ptr, len });
        ctx.binary_headers.push(super::vec::VecHeader { ptr, len: len as u64 });
        ctx.binary_caps.push(0);
        return Some(id as u64);
    }
    push_view(ctx, CowBinary::PinnedSlice { ptr, len })
}

pub(super) extern "C" fn jit_binary_clone(ctx: *mut JitContext, handle: u64) -> u64 {
    let ctx = unsafe { &mut *ctx };
    let idx = handle as usize;
    sync_binary_len(ctx, idx);
    match ctx.binaries.get(idx) {
        Some(CowBinary::PinnedSlice { ptr, len }) => {
            let (ptr, len) = (*ptr, *len);
            push_pinned_slice(ctx, ptr, len).unwrap_or(0)
        }
        Some(CowBinary::Shared { .. }) => {
            // W2-03: sync inline push length and disarm fast_cap BEFORE reading `end`,
            // then clone Shared view without permanently pinning the underlying buffer,
            // so persistent tail-appends stay O(1) amortized.
            invalidate_binary_cap(ctx, idx);
            let view = match &ctx.binaries[idx] {
                CowBinary::Shared { data, start, end } => CowBinary::Shared {
                    data: data.clone(),
                    start: *start,
                    end: *end,
                },
                _ => unreachable!(),
            };
            push_view(ctx, view).unwrap_or(0)
        }
        Some(CowBinary::Inline { .. } | CowBinary::External { .. } | CowBinary::ArcSlice { .. }) => {
            let view = ctx.binaries[idx].clone();
            push_view(ctx, view).unwrap_or(0)
        }
        None => {
            ctx.fault = FAULT_INVALID_VALUE;
            0
        }
    }
}

#[inline]
fn refresh_shared_headers(ctx: &mut JitContext, shared_ptr: *const SharedInner, base: *const u8) {
    for (i, bin) in ctx.binaries.iter().enumerate() {
        if let CowBinary::Shared { data, start, .. } = bin {
            if data.as_ptr() == shared_ptr {
                ctx.binary_headers[i].ptr = unsafe { base.add(*start) };
            }
        }
    }
}

#[inline]
fn append_bytes_persistent(ctx: &mut JitContext, idx: usize, extra: &[u8]) -> u64 {
    unsafe { append_bytes_persistent_raw(ctx, idx, extra.as_ptr(), extra.len()) }
}

/// # Safety
/// `extra_ptr` must be valid for reads of `extra_len` bytes for the duration of the call
/// (unless it aliases `ctx.binaries[idx]`'s own `SharedBytes`, which is handled via `extend_from_within`
/// without creating any live `&[u8]` reference across the `&mut Vec<u8>` borrow).
unsafe fn append_bytes_persistent_raw(
    ctx: &mut JitContext,
    idx: usize,
    extra_ptr: *const u8,
    extra_len: usize,
) -> u64 {
    invalidate_binary_cap(ctx, idx);
    let Some(len) = ctx.binaries.get(idx).map(CowBinary::len) else {
        ctx.fault = FAULT_INVALID_VALUE;
        return 0;
    };
    let Some(total) = len.checked_add(extra_len) else {
        ctx.fault = FAULT_INVALID_VALUE;
        return 0;
    };
    if total > max_heap_bytes() {
        ctx.fault = FAULT_INVALID_VALUE;
        return 0;
    }
    if total <= INLINE_BIN_CAP {
        let mut buf = InlineBuf::uninit();
        buf.write_at(0, ctx.binaries[idx].as_slice());
        if extra_len > 0 {
            buf.write_at(len, unsafe { std::slice::from_raw_parts(extra_ptr, extra_len) });
        }
        return push_inline_buf(ctx, buf, total).unwrap_or(0);
    }
    if let CowBinary::Shared { data, start, end } = &ctx.binaries[idx] {
        let data_rc = data.clone();
        let start = *start;
        let end = *end;
        let (vec_ptr, vec_len, old_cap) = unsafe {
            let v = &*data_rc.get();
            (v.as_ptr(), v.len(), v.capacity())
        };
        if !data_rc.is_pinned() && vec_len == end {
            let extra_addr = extra_ptr as usize;
            let base = vec_ptr as usize;
            let aliased = extra_len > 0
                && extra_addr >= base
                && extra_addr < base.saturating_add(old_cap);
            let needed = end.saturating_add(extra_len);
            if needed > old_cap {
                let est_new_cap = needed.max(old_cap.saturating_mul(2));
                let delta = est_new_cap - old_cap;
                if !check_alloc(ctx, delta) {
                    return 0;
                }
                let vec = unsafe { &mut *data_rc.get() };
                if !try_reserve_checked(ctx, vec, extra_len, delta) {
                    return 0;
                }
            }
            let (new_end, new_ptr) = if aliased {
                let rel_start = extra_addr - base;
                let rel_end = rel_start + extra_len;
                let vec = unsafe { &mut *data_rc.get() };
                vec.extend_from_within(rel_start..rel_end);
                (vec.len(), vec.as_ptr())
            } else {
                let vec = unsafe { &mut *data_rc.get() };
                if extra_len > 0 {
                    vec.extend_from_slice(unsafe { std::slice::from_raw_parts(extra_ptr, extra_len) });
                }
                (vec.len(), vec.as_ptr())
            };
            if new_ptr != vec_ptr {
                if data_rc.strong_count() == 2 {
                    ctx.binary_headers[idx].ptr = unsafe { new_ptr.add(start) };
                } else {
                    refresh_shared_headers(ctx, data_rc.as_ptr(), new_ptr);
                }
            }
            return push_view(ctx, CowBinary::Shared { data: data_rc, start, end: new_end }).unwrap_or(0);
        }
    }
    let avail_budget = if ctx.max_memory_bytes == usize::MAX {
        usize::MAX
    } else {
        ctx.max_memory_bytes.saturating_sub(ctx.heap_bytes)
    };
    let alloc_cap = total
        .max(len.saturating_mul(2))
        .max(32)
        .min(max_heap_bytes())
        .min(avail_budget)
        .max(total);
    let Some(mut owned) = try_alloc_vec(ctx, alloc_cap) else {
        return 0;
    };
    owned.extend_from_slice(ctx.binaries[idx].as_slice());
    if extra_len > 0 {
        owned.extend_from_slice(unsafe { std::slice::from_raw_parts(extra_ptr, extra_len) });
    }
    push_buffer(ctx, owned).unwrap_or(0)
}

pub(super) extern "C" fn jit_binary_push_wide(
    ctx: *mut JitContext,
    handle: u64,
    lo: u64,
    hi: u64,
    is_signed: u8,
    moved: u8,
) -> u64 {
    if hi != 0 || lo > 255 || (is_signed != 0 && (hi as i64) < 0) {
        unsafe { (*ctx).fault = FAULT_INVALID_VALUE };
        return 0;
    }
    jit_binary_push(ctx, handle, lo, 0, moved)
}

pub(super) extern "C" fn jit_binary_push_float(
    ctx: *mut JitContext,
    handle: u64,
    bits: u64,
    width_bytes: u8,
    moved: u8,
) -> u64 {
    let ctx_ref = unsafe { &mut *ctx };
    let mut tmp = [0u8; 8];
    let slice: &[u8] = if width_bytes == 4 {
        tmp[..4].copy_from_slice(&(bits as u32).to_be_bytes());
        &tmp[..4]
    } else {
        tmp.copy_from_slice(&bits.to_be_bytes());
        &tmp[..8]
    };
    let Some(rhs) = push_slice(ctx_ref, slice) else {
        ctx_ref.fault = FAULT_MEMORY;
        return 0;
    };
    jit_binary_concat(ctx, handle, rhs, moved)
}

pub(super) extern "C" fn jit_binary_push(
    ctx: *mut JitContext,
    handle: u64,
    byte_val: u64,
    is_signed: u8,
    moved: u8,
) -> u64 {
    let ctx = unsafe { &mut *ctx };
    let byte = if is_signed != 0 {
        let signed = byte_val as i64;
        if !(0..=255).contains(&signed) {
            ctx.fault = FAULT_INVALID_VALUE;
            return 0;
        }
        signed as u8
    } else {
        if byte_val > 255 {
            ctx.fault = FAULT_INVALID_VALUE;
            return 0;
        }
        byte_val as u8
    };
    let idx = handle as usize;
    if moved != 0 && idx < ctx.binaries.len() {
        sync_binary_len(ctx, idx);
        let len = ctx.binaries[idx].len();
        let Some(total) = len.checked_add(1) else {
            ctx.fault = FAULT_INVALID_VALUE;
            return 0;
        };
        if total > max_heap_bytes() {
            ctx.fault = FAULT_INVALID_VALUE;
            return 0;
        }
        match &mut ctx.binaries[idx] {
            CowBinary::Inline { len: ilen, buf } if total <= INLINE_BIN_CAP => {
                buf.write_byte(*ilen as usize, byte);
                *ilen = total as u8;
                ctx.binary_headers[idx].ptr = buf.as_ptr();
                ctx.binary_headers[idx].len = total as u64;
                return handle;
            }
            CowBinary::Inline { len: ilen, buf } => {
                let old_len = *ilen as usize;
                let old_buf = *buf;
                let req_cap = total.max(128);
                let Some(mut owned) = try_alloc_vec(ctx, req_cap) else {
                    return 0;
                };
                owned.extend_from_slice(unsafe { old_buf.as_slice(old_len) });
                owned.push(byte);
                let cap = owned.capacity();
                let ptr = owned.as_ptr();
                ctx.binaries[idx] = CowBinary::Shared {
                    data: SharedBytes::new(owned),
                    start: 0,
                    end: total,
                };
                ctx.binary_headers[idx] = super::vec::VecHeader { ptr, len: total as u64 };
                ctx.binary_caps[idx] = cap.min(max_heap_bytes()) as u64;
                note_writable_bin(ctx, idx, ctx.binary_caps[idx]);
                return handle;
            }
            CowBinary::Shared { data, start, end }
                if *start == 0 && data.strong_count() == 1 && !data.is_pinned() =>
            {
                let data_ptr = data.get();
                let (vec_len, old_cap) = unsafe {
                    let v = &*data_ptr;
                    (v.len(), v.capacity())
                };
                if vec_len == *end {
                    let need_grow = vec_len == old_cap;
                    if need_grow {
                        let grow = old_cap.max(128);
                        if !check_alloc(ctx, grow) {
                            return 0;
                        }
                        if !try_reserve_checked(ctx, unsafe { &mut *data_ptr }, grow, grow) {
                            return 0;
                        }
                    }
                    let (new_cap, new_ptr) = unsafe {
                        let vec = &mut *data_ptr;
                        vec.push(byte);
                        (vec.capacity(), vec.as_ptr())
                    };
                    if let CowBinary::Shared { end, .. } = &mut ctx.binaries[idx] {
                        *end = total;
                    }
                    ctx.binary_headers[idx] = super::vec::VecHeader { ptr: new_ptr, len: total as u64 };
                    ctx.binary_caps[idx] = new_cap.min(max_heap_bytes()) as u64;
                    note_writable_bin(ctx, idx, ctx.binary_caps[idx]);
                    return handle;
                }
            }
            _ => {}
        }
    }
    append_bytes_persistent(ctx, idx, &[byte])
}

/// Delay the first append only across infallible scalar instructions. Both
/// handles must be consumed, so the intermediate buffer cannot be observed.
#[allow(dead_code)]
pub(super) fn pair_follows(
    f: &celc_mir::nested::Function, ops: &[celc_mir::nested::Op], block: usize,
    first: usize, intermediate: celc_mir::nested::Reg,
    plan: &celc_mir::vector_liveness::VectorPlan,
) -> bool {
    use celc_mir::nested::{Binary, Op};
    use celc_mir::sum_layout::{Value, ValueShape};
    let mut divisor = None;
    for (at, op) in ops.iter().enumerate().skip(first + 1).take(8) {
        match op {
            Op::BinaryPush { source, .. } => return *source == intermediate && plan.moves_update_source(block, at),
            Op::Const { dest, value: Value::U64(n) } => divisor = (*n != 0).then_some(*dest),
            Op::Binary { op: Binary::Divide | Binary::Remainder, left, right, .. }
                if f.kinds[left.0] == ValueShape::U64 && Some(*right) == divisor => {}
            Op::Binary { op: Binary::Bits(bit), left, .. }
                if !bit.is_shift() && f.kinds[left.0] == ValueShape::U64 => {}
            _ => return false,
        }
    }
    false
}

#[inline]
fn try_append_bytes_in_place(ctx: &mut JitContext, idx: usize, extra: &[u8]) -> Option<u64> {
    if idx >= ctx.binaries.len() {
        return None;
    }
    sync_binary_len(ctx, idx);
    let len = ctx.binaries[idx].len();
    let Some(total) = len.checked_add(extra.len()) else {
        ctx.fault = FAULT_INVALID_VALUE;
        return Some(0);
    };
    if total > max_heap_bytes() {
        ctx.fault = FAULT_INVALID_VALUE;
        return Some(0);
    }
    match &mut ctx.binaries[idx] {
        CowBinary::Inline { len: ilen, buf } if total <= INLINE_BIN_CAP => {
            buf.write_at(*ilen as usize, extra);
            *ilen = total as u8;
            ctx.binary_headers[idx].ptr = buf.as_ptr();
            ctx.binary_headers[idx].len = total as u64;
            return Some(idx as u64);
        }
        CowBinary::Inline { len: ilen, buf } => {
            let old_len = *ilen as usize;
            let old_buf = *buf;
            let req_cap = total.max(128);
            let Some(mut owned) = try_alloc_vec(ctx, req_cap) else {
                return Some(0);
            };
            owned.extend_from_slice(unsafe { old_buf.as_slice(old_len) });
            owned.extend_from_slice(extra);
            let cap = owned.capacity();
            let ptr = owned.as_ptr();
            ctx.binaries[idx] = CowBinary::Shared {
                data: SharedBytes::new(owned),
                start: 0,
                end: total,
            };
            ctx.binary_headers[idx] = super::vec::VecHeader { ptr, len: total as u64 };
            ctx.binary_caps[idx] = cap.min(max_heap_bytes()) as u64;
            note_writable_bin(ctx, idx, ctx.binary_caps[idx]);
            return Some(idx as u64);
        }
        CowBinary::Shared { data, start, end }
            if *start == 0 && data.strong_count() == 1 && !data.is_pinned() =>
        {
            let data_ptr = data.get();
            let (vec_len, old_cap) = unsafe {
                let v = &*data_ptr;
                (v.len(), v.capacity())
            };
            if vec_len == *end {
                if total > old_cap {
                    let grow = old_cap.max(128).max(extra.len());
                    if !check_alloc(ctx, grow) {
                        return Some(0);
                    }
                    if !try_reserve_checked(ctx, unsafe { &mut *data_ptr }, grow, grow) {
                        return Some(0);
                    }
                }
                let (new_cap, new_ptr) = unsafe {
                    let vec = &mut *data_ptr;
                    vec.extend_from_slice(extra);
                    (vec.capacity(), vec.as_ptr())
                };
                if let CowBinary::Shared { end, .. } = &mut ctx.binaries[idx] {
                    *end = total;
                }
                ctx.binary_headers[idx] = super::vec::VecHeader { ptr: new_ptr, len: total as u64 };
                ctx.binary_caps[idx] = new_cap.min(max_heap_bytes()) as u64;
                note_writable_bin(ctx, idx, ctx.binary_caps[idx]);
                return Some(idx as u64);
            }
        }
        _ => {}
    }
    None
}

#[inline(always)]
fn push_inline_buf(ctx: &mut JitContext, buf: InlineBuf, n: usize) -> Option<u64> {
    debug_assert!(n <= INLINE_BIN_CAP);
    let view = CowBinary::Inline { len: n as u8, buf };
    let id = ctx.binaries.len();
    if id < ctx.binaries.capacity()
        && id < ctx.binary_headers.capacity()
        && id < ctx.binary_caps.capacity()
        && ctx.heap_cells_len == ctx.heap_pure_base_len
        && ctx.cons_bytes_len == ctx.cons_bytes_base
    {
        let next = ctx.heap_bytes.saturating_add(size_of::<super::vec::VecHeader<u8>>());
        if next > ctx.max_memory_bytes {
            ctx.fault = FAULT_MEMORY;
            return None;
        }
        ctx.heap_bytes = next;
        unsafe {
            let bin_slot = ctx.binaries.push_unchecked_ptr(view);
            let ptr = match &*bin_slot {
                CowBinary::Inline { buf, .. } => buf.as_ptr(),
                _ => std::hint::unreachable_unchecked(),
            };
            ctx.binary_headers.as_mut_ptr().add(id).write(super::vec::VecHeader { ptr, len: n as u64 });
            ctx.binary_headers.set_len(id + 1);
            ctx.binary_caps.as_mut_ptr().add(id).write(INLINE_BIN_CAP as u64);
            ctx.binary_caps.set_len(id + 1);
        }
        note_writable_bin(ctx, id, INLINE_BIN_CAP as u64);
        return Some(id as u64);
    }
    push_view(ctx, view)
}

#[inline(always)]
fn push_inline_n(ctx: &mut JitContext, bytes: &[u8]) -> Option<u64> {
    let n = bytes.len();
    debug_assert!(n <= INLINE_BIN_CAP);
    push_inline_buf(ctx, InlineBuf::from_slice(bytes), n)
}

pub(super) extern "C" fn jit_binary_from_u64(
    raw: *mut JitContext,
    packed: u64,
    len_and_bad: u8,
) -> u64 {
    let ctx = unsafe { &mut *raw };
    if (len_and_bad & 0x80) != 0 {
        if !check_alloc(ctx, size_of::<super::vec::VecHeader<u8>>()) {
            return 0;
        }
        ctx.fault = FAULT_INVALID_VALUE;
        return 0;
    }
    let len = (len_and_bad & 0x7f) as usize;
    if len > 8 {
        ctx.fault = FAULT_INVALID_VALUE;
        return 0;
    }
    push_inline_buf(ctx, InlineBuf::from_word_bytes(packed.to_le_bytes()), len).unwrap_or(0)
}

pub(super) extern "C" fn jit_binary_from_u64_scratch(
    raw: *mut JitContext,
    packed: u64,
    len_and_bad: u8,
    scratch_slot: u8,
) -> u64 {
    let ctx = unsafe { &mut *raw };
    if (len_and_bad & 0x80) != 0 {
        if !check_alloc(ctx, size_of::<super::vec::VecHeader<u8>>()) {
            return 0;
        }
        ctx.fault = FAULT_INVALID_VALUE;
        return 0;
    }
    let len = (len_and_bad & 0x7f) as usize;
    if len > 8 {
        ctx.fault = FAULT_INVALID_VALUE;
        return 0;
    }
    if scratch_slot <= 1 {
        let si = scratch_slot as usize;
        let existing = ctx.scratch_bin_handles[si];
        if existing != u64::MAX {
            let eidx = existing as usize;
            if let Some(CowBinary::Inline { len: ilen, buf }) = ctx.binaries.get_mut(eidx) {
                buf.write_at(0, &packed.to_le_bytes()[..len]);
                *ilen = len as u8;
                let ptr = buf.as_ptr();
                ctx.binary_headers[eidx] = super::vec::VecHeader { ptr, len: len as u64 };
                ctx.binary_caps[eidx] = INLINE_BIN_CAP as u64;
                note_writable_bin(ctx, eidx, INLINE_BIN_CAP as u64);
                return existing;
            }
        }
        let h = push_inline_buf(ctx, InlineBuf::from_word_bytes(packed.to_le_bytes()), len).unwrap_or(0);
        if ctx.fault == 0 {
            ctx.scratch_bin_handles[si] = h;
        }
        return h;
    }
    push_inline_buf(ctx, InlineBuf::from_word_bytes(packed.to_le_bytes()), len).unwrap_or(0)
}

pub(super) extern "C" fn jit_binary_from_u64_concat_const(
    raw: *mut JitContext,
    packed: u64,
    len_and_bad: u8,
    const_id: u64,
    scratch_slot: u8,
) -> u64 {
    let ctx = unsafe { &mut *raw };
    if (len_and_bad & 0x80) != 0 {
        if !check_alloc(ctx, size_of::<super::vec::VecHeader<u8>>()) {
            return 0;
        }
        ctx.fault = FAULT_INVALID_VALUE;
        return 0;
    }
    let len = (len_and_bad & 0x7f) as usize;
    if len > 8 || ctx.const_bytes.is_null() {
        ctx.fault = FAULT_INVALID_VALUE;
        return 0;
    }
    let pool = unsafe { &*ctx.const_bytes };
    let Some(shared) = pool.get(const_id as usize) else {
        ctx.fault = FAULT_INVALID_VALUE;
        return 0;
    };
    let tail: &[u8] = shared.as_ref();
    let Some(total) = len.checked_add(tail.len()) else {
        ctx.fault = FAULT_INVALID_VALUE;
        return 0;
    };
    if total > max_heap_bytes() {
        ctx.fault = FAULT_INVALID_VALUE;
        return 0;
    }
    let prefix = packed.to_le_bytes();
    if total <= INLINE_BIN_CAP {
        if scratch_slot <= 1 {
            let si = scratch_slot as usize;
            let existing = ctx.scratch_bin_handles[si];
            if existing != u64::MAX {
                let eidx = existing as usize;
                if let Some(CowBinary::Inline { len: ilen, buf }) = ctx.binaries.get_mut(eidx) {
                    buf.write_at(0, &prefix[..len]);
                    buf.write_at(len, tail);
                    *ilen = total as u8;
                    let ptr = buf.as_ptr();
                    ctx.binary_headers[eidx] = super::vec::VecHeader { ptr, len: total as u64 };
                    ctx.binary_caps[eidx] = INLINE_BIN_CAP as u64;
                    note_writable_bin(ctx, eidx, INLINE_BIN_CAP as u64);
                    return existing;
                }
            }
            let mut combined = InlineBuf::uninit();
            combined.write_at(0, &prefix[..len]);
            combined.write_at(len, tail);
            let h = push_inline_buf(ctx, combined, total).unwrap_or(0);
            if ctx.fault == 0 {
                ctx.scratch_bin_handles[si] = h;
            }
            return h;
        }
        let mut combined = InlineBuf::uninit();
        combined.write_at(0, &prefix[..len]);
        combined.write_at(len, tail);
        return push_inline_buf(ctx, combined, total).unwrap_or(0);
    }
    let req_cap = total.max(64).min(max_heap_bytes());
    let Some(mut owned) = try_alloc_vec(ctx, req_cap) else {
        return 0;
    };
    owned.extend_from_slice(&prefix[..len]);
    owned.extend_from_slice(tail);
    push_view(ctx, CowBinary::Shared {
        data: SharedBytes::new(owned),
        start: 0,
        end: total,
    }).unwrap_or(0)
}

pub(super) extern "C" fn jit_binary_from_u64_concat(
    raw: *mut JitContext,
    packed: u64,
    len_and_bad: u8,
    right: u64,
) -> u64 {
    let ctx = unsafe { &mut *raw };
    if (len_and_bad & 0x80) != 0 {
        if !check_alloc(ctx, size_of::<super::vec::VecHeader<u8>>()) {
            return 0;
        }
        ctx.fault = FAULT_INVALID_VALUE;
        return 0;
    }
    let len = (len_and_bad & 0x7f) as usize;
    if len > 8 {
        ctx.fault = FAULT_INVALID_VALUE;
        return 0;
    }
    let r_idx = right as usize;
    sync_binary_len(ctx, r_idx);
    let prefix = packed.to_le_bytes();
    if let Some(CowBinary::Inline { len: rlen, buf: rbuf }) = ctx.binaries.get(r_idx) {
        let rlen = *rlen as usize;
        let total = len + rlen;
        if total <= INLINE_BIN_CAP {
            let mut combined = InlineBuf::uninit();
            combined.write_at(0, &prefix[..len]);
            combined.write_at(len, unsafe { rbuf.as_slice(rlen) });
            return push_inline_buf(ctx, combined, total).unwrap_or(0);
        }
    }
    let Some(r_len) = ctx.binaries.get(r_idx).map(CowBinary::len) else {
        ctx.fault = FAULT_INVALID_VALUE;
        return 0;
    };
    let Some(total) = len.checked_add(r_len) else {
        ctx.fault = FAULT_INVALID_VALUE;
        return 0;
    };
    if total > max_heap_bytes() {
        ctx.fault = FAULT_INVALID_VALUE;
        return 0;
    }
    let req_cap = total.max(128);
    let Some(mut owned) = try_alloc_vec(ctx, req_cap) else {
        return 0;
    };
    owned.extend_from_slice(&prefix[..len]);
    owned.extend_from_slice(ctx.binaries[r_idx].as_slice());
    push_view(ctx, CowBinary::Shared {
        data: SharedBytes::new(owned),
        start: 0,
        end: total,
    }).unwrap_or(0)
}

pub(super) extern "C" fn jit_binary_push_u64(
    raw: *mut JitContext,
    handle: u64,
    packed: u64,
    len_and_bad: u8,
) -> u64 {
    let ctx = unsafe { &mut *raw };
    if (len_and_bad & 0x80) != 0 {
        ctx.fault = FAULT_INVALID_VALUE;
        return 0;
    }
    let len = (len_and_bad & 0x7f) as usize;
    if len > 8 {
        ctx.fault = FAULT_INVALID_VALUE;
        return 0;
    }
    let bytes = packed.to_le_bytes();
    if let Some(res) = try_append_bytes_in_place(ctx, handle as usize, &bytes[..len]) {
        return res;
    }
    append_bytes_persistent(ctx, handle as usize, &bytes[..len])
}

pub(super) extern "C" fn jit_binary_push_pair(raw: *mut JitContext, handle: u64, a: u64, b: u64) -> u64 {
    let ctx = unsafe { &mut *raw };
    if (a | b) <= 255 {
        let pair = [a as u8, b as u8];
        if let Some(res) = try_append_bytes_in_place(ctx, handle as usize, &pair) {
            return res;
        }
        return append_bytes_persistent(ctx, handle as usize, &pair);
    }
    let h1 = jit_binary_push(raw, handle, a, 0, 1);
    if unsafe { (*raw).fault } == 0 {
        jit_binary_push(raw, h1, b, 0, 1)
    } else {
        0
    }
}

pub(super) extern "C" fn jit_binary_concat(
    ctx: *mut JitContext,
    left: u64,
    right: u64,
    moved: u8,
) -> u64 {
    let ctx = unsafe { &mut *ctx };
    let l_idx = left as usize;
    let r_idx = right as usize;
    sync_binary_len(ctx, r_idx);
    if moved != 0 && l_idx != r_idx {
        let mut inline_tmp = InlineBuf::uninit();
        let inline_rlen = match ctx.binaries.get(r_idx) {
            Some(CowBinary::Inline { len: rlen, buf: rbuf }) => {
                let n = *rlen as usize;
                inline_tmp.write_at(0, unsafe { rbuf.as_slice(n) });
                Some(n)
            }
            _ => None,
        };
        if let Some(rlen) = inline_rlen {
            if let Some(res) = try_append_bytes_in_place(ctx, l_idx, unsafe { inline_tmp.as_slice(rlen) }) {
                return res;
            }
        } else if let Some(r_view) = ctx.binaries.get(r_idx).cloned() {
            if let Some(res) = try_append_bytes_in_place(ctx, l_idx, r_view.as_slice()) {
                return res;
            }
            let (r_ptr, r_len) = {
                let s = r_view.as_slice();
                (s.as_ptr(), s.len())
            };
            return unsafe { append_bytes_persistent_raw(ctx, l_idx, r_ptr, r_len) };
        } else {
            ctx.fault = FAULT_INVALID_VALUE;
            return 0;
        }
    }
    let Some(r_view) = ctx.binaries.get(r_idx).cloned() else {
        ctx.fault = FAULT_INVALID_VALUE;
        return 0;
    };
    let (r_ptr, r_len) = {
        let s = r_view.as_slice();
        (s.as_ptr(), s.len())
    };
    unsafe { append_bytes_persistent_raw(ctx, l_idx, r_ptr, r_len) }
}

pub(super) extern "C" fn jit_binary_eq(ctx: *mut JitContext, left: u64, right: u64) -> u8 {
    let ctx = unsafe { &*ctx };
    if left == right {
        return u8::from(binary_slice(ctx, left as usize).is_some());
    }
    match (binary_slice(ctx, left as usize), binary_slice(ctx, right as usize)) {
        (Some(a), Some(b)) => u8::from(a == b),
        _ => 0,
    }
}

pub(super) extern "C" fn jit_binary_slice(
    ctx: *mut JitContext,
    handle: u64,
    start_raw: u64,
    start_signed: u8,
    end_raw: u64,
    end_signed: u8,
    moved: u8,
) -> u64 {
    let ctx = unsafe { &mut *ctx };
    let parse = |raw: u64, signed: u8| -> Option<usize> {
        if signed != 0 {
            usize::try_from(raw as i64).ok()
        } else {
            usize::try_from(raw).ok()
        }
    };
    let (Some(start), Some(end)) = (parse(start_raw, start_signed), parse(end_raw, end_signed)) else {
        ctx.fault = FAULT_BOUNDS;
        return 0;
    };
    let idx = handle as usize;
    sync_binary_len(ctx, idx);
    match ctx.binaries.get(idx) {
        Some(CowBinary::PinnedSlice { ptr, len }) => {
            if start > end || end > *len {
                ctx.fault = FAULT_BOUNDS;
                return 0;
            }
            let sub_len = end - start;
            let sub_ptr = if sub_len == 0 { *ptr } else { unsafe { ptr.add(start) } };
            if moved != 0 {
                ctx.binaries[idx] = CowBinary::PinnedSlice { ptr: sub_ptr, len: sub_len };
                ctx.binary_headers[idx] = super::vec::VecHeader { ptr: sub_ptr, len: sub_len as u64 };
                return handle;
            }
            push_pinned_slice(ctx, sub_ptr, sub_len).unwrap_or(0)
        }
        Some(CowBinary::Shared { .. }) => {
            let cur_len = ctx.binaries[idx].len();
            if start > end || end > cur_len {
                ctx.fault = FAULT_BOUNDS;
                return 0;
            }
            let (ptr, _len) = pin_shared_binary(ctx, idx);
            let sub_len = end - start;
            let sub_ptr = if sub_len == 0 { ptr } else { unsafe { ptr.add(start) } };
            if moved != 0 {
                ctx.binaries[idx] = CowBinary::PinnedSlice { ptr: sub_ptr, len: sub_len };
                ctx.binary_headers[idx] = super::vec::VecHeader { ptr: sub_ptr, len: sub_len as u64 };
                return handle;
            }
            push_pinned_slice(ctx, sub_ptr, sub_len).unwrap_or(0)
        }
        Some(CowBinary::External { .. } | CowBinary::ArcSlice { .. }) => {
            let Some(view) = ctx.binaries[idx].slice_view(start, end) else {
                ctx.fault = FAULT_BOUNDS;
                return 0;
            };
            if moved != 0 {
                ctx.binaries[idx] = view;
                let slice = ctx.binaries[idx].as_slice();
                ctx.binary_headers[idx] = super::vec::VecHeader { ptr: slice.as_ptr(), len: slice.len() as u64 };
                return handle;
            }
            push_view(ctx, view).unwrap_or(0)
        }
        Some(CowBinary::Inline { .. }) => {
            if moved != 0 {
                let cur_len = ctx.binaries[idx].len();
                if start > end || end > cur_len {
                    ctx.fault = FAULT_BOUNDS;
                    return 0;
                }
                let sub_len = end - start;
                if let CowBinary::Inline { len, buf } = &mut ctx.binaries[idx] {
                    unsafe {
                        buf.copy_within_to_zero(start, end);
                    }
                    *len = sub_len as u8;
                    ctx.binary_headers[idx] = super::vec::VecHeader { ptr: buf.as_ptr(), len: sub_len as u64 };
                }
                return handle;
            }
            let Some(view) = ctx.binaries[idx].slice_view(start, end) else {
                ctx.fault = FAULT_BOUNDS;
                return 0;
            };
            push_view(ctx, view).unwrap_or(0)
        }
        None => {
            ctx.fault = FAULT_INVALID_VALUE;
            0
        }
    }
}

pub(super) extern "C" fn jit_binary_slice_u64_moved(
    ctx: *mut JitContext,
    handle: u64,
    start: u64,
    end: u64,
) -> u64 {
    let ctx = unsafe { &mut *ctx };
    let start = start as usize;
    let end = end as usize;
    let idx = handle as usize;
    if let Some(CowBinary::PinnedSlice { ptr, len }) = ctx.binaries.get_mut(idx) {
        if start <= end && end <= *len {
            let sub_len = end - start;
            let sub_ptr = if sub_len == 0 { *ptr } else { unsafe { ptr.add(start) } };
            *ptr = sub_ptr;
            *len = sub_len;
            ctx.binary_headers[idx] = super::vec::VecHeader { ptr: sub_ptr, len: sub_len as u64 };
            return handle;
        }
        ctx.fault = FAULT_BOUNDS;
        return 0;
    }
    jit_binary_slice(ctx, handle, start as u64, 0, end as u64, 0, 1)
}

type BinaryPoolBufs = (BinaryPool, Vec<super::vec::VecHeader<u8>>, Vec<u64>);

thread_local! {
    static BINARY_POOL: std::cell::RefCell<Option<BinaryPoolBufs>> =
        const { std::cell::RefCell::new(None) };
}

pub(super) fn take_pooled_buffers() -> BinaryPoolBufs {
    BINARY_POOL
        .try_with(|slot| slot.try_borrow_mut().ok().and_then(|mut g| g.take()))
        .ok()
        .flatten()
        .unwrap_or_else(|| (BinaryPool::new(), Vec::new(), Vec::new()))
}

pub(super) fn recycle_buffers(
    binaries: &mut BinaryPool,
    headers: &mut Vec<super::vec::VecHeader<u8>>,
    caps: &mut Vec<u64>,
) {
    let cap = binaries.capacity();
    if cap == 0 || cap > crate::hw_limits::max_pooled_binaries() {
        return;
    }
    binaries.clear();
    headers.clear();
    caps.clear();
    let b = std::mem::take(binaries);
    let h = std::mem::take(headers);
    let c = std::mem::take(caps);
    let _ = BINARY_POOL.try_with(|slot| {
        if let Ok(mut guard) = slot.try_borrow_mut() {
            if guard.as_ref().is_none_or(|(eb, _, _)| eb.capacity() < cap) {
                *guard = Some((b, h, c));
            }
        }
    });
}

const _: fn() = || { fn assert_send<T: Send>() {} assert_send::<CowBinary>(); };

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cow_binary_clone_slice_and_64kib_append_isolation() {
        #[cfg(target_pointer_width = "64")]
        assert!(
            std::mem::size_of::<CowBinary>() <= 48,
            "CowBinary must stay within a single 64B cache line (got {}B)",
            std::mem::size_of::<CowBinary>()
        );
        // Exact inline vs heap spill boundary.
        let b_inline = CowBinary::from_slice(&[b'x'; INLINE_BIN_CAP]);
        assert!(matches!(b_inline, CowBinary::Inline { .. }));
        let b_inline_clone = b_inline.clone();
        assert_eq!(b_inline.as_slice(), b_inline_clone.as_slice());
        let b_heap = CowBinary::from_slice(&[b'y'; INLINE_BIN_CAP + 1]);
        assert!(!matches!(b_heap, CowBinary::Inline { .. }), "binary > INLINE_BIN_CAP must spill off inline storage");

        let payload: Vec<u8> = (0..65_536usize).map(|i| (i.wrapping_mul(31) & 0xFF) as u8).collect();
        crate::cranelift_jit::with_test_ctx(|ctx| {
            let big = CowBinary::from_vec(payload.clone());
            let big_clone = big.clone();
            let big_slice = big.slice_view(1024, 65_536 - 1024).unwrap();

            // Verify clone and slice share the exact same underlying heap buffer before mutation.
            let big_ptr = big.as_slice().as_ptr();
            assert_eq!(big_clone.as_slice().as_ptr(), big_ptr, "clone must share backing buffer");
            assert_eq!(big_slice.as_slice().as_ptr(), unsafe { big_ptr.add(1024) });

            let big_h = push_view(ctx, big).expect("push big");
            let clone_h = push_view(ctx, big_clone).expect("push big_clone");
            let slice_h = push_view(ctx, big_slice).expect("push big_slice");

            // Call the real CoW append path while strong_count > 1.
            let suffix = b"__appended_64k_suffix__";
            let mutated_h = append_bytes_persistent(ctx, clone_h as usize, suffix);
            assert_ne!(mutated_h, u64::MAX);
            assert_eq!(ctx.fault, crate::cranelift_jit::FAULT_NONE);

            let orig_bytes = ctx.binaries[big_h as usize].as_slice();
            let slice_bytes = ctx.binaries[slice_h as usize].as_slice();
            let mutated_bytes = ctx.binaries[mutated_h as usize].as_slice();

            assert_eq!(orig_bytes.len(), 65_536);
            assert_eq!(orig_bytes, payload.as_slice());
            assert_eq!(slice_bytes, &payload[1024..65_536 - 1024]);
            assert_eq!(mutated_bytes.len(), 65_536 + suffix.len());
            assert_eq!(&mutated_bytes[..65_536], payload.as_slice());
            assert_eq!(&mutated_bytes[65_536..], suffix);
            // A second divergent append on `big` (whose end < tail after `mutated` extended the buffer)
            // MUST detach to a fresh buffer, preserving `orig`, `slice`, and `mutated` bit-for-bit.
            let suffix2 = b"__diverged_suffix_2__";
            let mutated2_h = append_bytes_persistent(ctx, big_h as usize, suffix2);
            assert_ne!(mutated2_h, u64::MAX);
            assert_eq!(ctx.fault, crate::cranelift_jit::FAULT_NONE);
            let orig_after = ctx.binaries[big_h as usize].as_slice();
            let slice_after = ctx.binaries[slice_h as usize].as_slice();
            let mutated_after = ctx.binaries[mutated_h as usize].as_slice();
            let mutated2_bytes = ctx.binaries[mutated2_h as usize].as_slice();
            assert_eq!(orig_after, payload.as_slice());
            assert_eq!(slice_after, &payload[1024..65_536 - 1024]);
            assert_eq!(&mutated_after[65_536..], suffix);
            assert_eq!(&mutated2_bytes[..65_536], payload.as_slice());
            assert_eq!(&mutated2_bytes[65_536..], suffix2);
            assert_ne!(mutated2_bytes.as_ptr(), mutated_after.as_ptr(), "divergent append on shared prefix must detach");
        });

        // External and ArcSlice zero-copy round-trips preserve exact bytes.
        let ext = CowBinary::from_shared(&celc_mir::sum_layout::SharedBytes::from_vec(payload.clone()));
        assert!(matches!(ext, CowBinary::External { .. }));
        assert_eq!(ext.to_shared_bytes().as_slice(), payload.as_slice());
    }

    #[test]
    fn binary_pool_segmented_stable_addresses_and_truncate_differential() {
        let mut pool = BinaryPool::new();
        let mut oracle: Vec<Vec<u8>> = Vec::new();
        for i in 0..2500usize {
            let bytes = format!("b{i:04}").into_bytes();
            pool.push(CowBinary::from_slice(&bytes));
            oracle.push(bytes);
        }
        // Record pointer to slot 0 (inline) before growing across another chunk boundary.
        let ptr0_before = pool.get(0).unwrap().as_slice().as_ptr();
        for i in 2500..3500usize {
            let bytes = format!("b{i:04}").into_bytes();
            pool.push(CowBinary::from_slice(&bytes));
            oracle.push(bytes);
        }
        let ptr0_after = pool.get(0).unwrap().as_slice().as_ptr();
        assert_eq!(ptr0_before, ptr0_after, "segmented BinaryPool must never relocate inline slots");
        assert_eq!(pool.len(), oracle.len());
        for (i, exp) in oracle.iter().enumerate() {
            assert_eq!(pool[i].as_slice(), exp.as_slice());
        }

        // Truncate across chunk boundary and re-push.
        pool.truncate(900);
        oracle.truncate(900);
        assert_eq!(pool.len(), 900);
        for i in 0..300usize {
            let bytes = vec![(i & 0xFF) as u8; 40];
            pool.push(CowBinary::from_vec(bytes.clone()));
            oracle.push(bytes);
        }
        assert_eq!(pool.len(), oracle.len());
        for (i, exp) in oracle.iter().enumerate() {
            assert_eq!(pool[i].as_slice(), exp.as_slice());
        }
        pool.clear();
        assert_eq!(pool.len(), 0);
    }
}
