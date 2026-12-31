//! Invocation-local `Heap<T>` / `Owned<T>` cell arena for Tier 1 Cranelift JIT.
//!
//! Inline cells (<= 4 u64 slots) live in flat contiguous `inline_data` + `meta`
//! arrays whose pointers/len/cap are mirrored into `JitContext`, allowing
//! Cranelift IR to inline both `HeapPack` and `HeapUnpack` in a few instructions.

use std::cell::RefCell;

use super::{JitContext, FAULT_MEMORY};

pub(super) const INLINE_WORDS: usize = 4;
pub(super) const META_INLINE_HEAP: u8 = 0;
pub(super) const META_INLINE_OWNED: u8 = 1;
const META_WIDE_HEAP: u8 = 2;
const META_WIDE_OWNED: u8 = 3;
/// High bit tagging a compact 16-byte cons-cell byte-offset handle.
/// `CONS_HANDLE_BIT | 0` represents `Nil` (pointing to `[0, 0]` sentinel slot 0);
/// `CONS_HANDLE_BIT | byte_off` (`byte_off >= 16`, 16-byte aligned) points to
/// `[head, tail_handle]` at `cons_cells_ptr + byte_off`.
pub(super) const CONS_HANDLE_BIT: u64 = 1u64 << 63;
pub(super) static EMPTY_CONS_SENTINEL: [u64; 2] = [0, 0];

type CellPoolBufs = (Vec<[u64; INLINE_WORDS]>, Vec<u8>, Vec<[u64; 2]>);

thread_local! {
    static CELL_POOL: RefCell<Option<CellPoolBufs>> = const { RefCell::new(None) };
}

pub(super) struct Cells {
    pub(super) inline_data: Vec<[u64; INLINE_WORDS]>,
    pub(super) meta: Vec<u8>,
    pub(super) cons_data: Vec<[u64; 2]>,
}

impl Drop for Cells {
    fn drop(&mut self) {
        let cap = self.inline_data.capacity();
        let cons_cap = self.cons_data.capacity();
        let max_pooled = crate::hw_limits::max_pooled_cells();
        if (cap == 0 && cons_cap == 0) || cap > max_pooled || cons_cap > max_pooled {
            return;
        }
        self.inline_data.clear();
        self.meta.clear();
        self.cons_data.clear();
        let data = std::mem::take(&mut self.inline_data);
        let meta = std::mem::take(&mut self.meta);
        let cons = std::mem::take(&mut self.cons_data);
        let _ = CELL_POOL.try_with(|slot| {
            if let Ok(mut guard) = slot.try_borrow_mut() {
                let score = cap.max(cons_cap);
                if guard
                    .as_ref()
                    .is_none_or(|(d, _, c)| d.capacity().max(c.capacity()) < score)
                {
                    *guard = Some((data, meta, cons));
                }
            }
        });
    }
}

impl Cells {
    #[inline]
    pub(super) fn empty() -> Self {
        Self {
            inline_data: Vec::new(),
            meta: Vec::new(),
            cons_data: Vec::new(),
        }
    }

    pub(super) fn new() -> Self {
        let pooled = CELL_POOL
            .try_with(|slot| slot.try_borrow_mut().ok().and_then(|mut g| g.take()))
            .ok()
            .flatten();
        match pooled {
            Some((inline_data, meta, cons_data)) => Self {
                inline_data,
                meta,
                cons_data,
            },
            None => Self {
                inline_data: Vec::new(),
                meta: Vec::new(),
                cons_data: Vec::new(),
            },
        }
    }

    #[inline]
    pub(super) fn sync_cons_len(&mut self, byte_len: usize) {
        let len = byte_len >> 4;
        if len > self.cons_data.len() && self.cons_data.capacity() >= len {
            // SAFETY: Cranelift IR only advances `ctx.cons_bytes_len` after
            // initializing each 16-byte `[head, tail]` slot within capacity.
            unsafe {
                self.cons_data.set_len(len);
            }
        }
    }

    /// Sync Vec lengths after JIT inline fast-path appends.
    #[inline]
    pub(super) fn sync_len(&mut self, len: usize, pure_prefix: usize) {
        assert!(
            len <= self.inline_data.capacity() && len <= self.meta.capacity(),
            "heap_cells sync_len exceeded capacity"
        );
        if len > self.inline_data.len() {
            // SAFETY: Cranelift IR only increments `ctx.heap_cells_len` after
            // initializing `inline_data[idx]` within capacity.
            unsafe {
                self.inline_data.set_len(len);
            }
        }
        // Pure-inline appends (`idx < pure_prefix`) omit per-cell meta stores and
        // rely on lazy zero-fill. General inline appends (`idx >= pure_prefix`,
        // including Owned cells) write `meta[idx]` directly before advancing `len`,
        // so we must NOT overwrite them with `META_INLINE_HEAP`.
        let pure_end = pure_prefix.min(len);
        if pure_end > self.meta.len() {
            self.meta.resize(pure_end, META_INLINE_HEAP);
        }
        if len > self.meta.len() {
            // SAFETY: Every slot in `pure_end..len` had its meta byte initialized
            // by the Cranelift general inline fast path before `heap_cells_len` grew.
            unsafe {
                self.meta.set_len(len);
            }
        }
    }

    fn ensure_cap(&mut self) {
        let len = self.inline_data.len();
        let cap = self.inline_data.capacity().min(self.meta.capacity());
        if len < cap {
            return;
        }
        let next_cap = if cap == 0 { 64 } else { cap.saturating_mul(2) };
        let add_data = next_cap.saturating_sub(self.inline_data.len());
        if self.inline_data.capacity() < next_cap {
            self.inline_data.reserve(add_data);
        }
        let add_meta = next_cap.saturating_sub(self.meta.len());
        if self.meta.capacity() < next_cap {
            self.meta.reserve(add_meta);
        }
    }

    fn push_raw(&mut self, words: [u64; INLINE_WORDS], meta: u8) -> u64 {
        self.ensure_cap();
        let handle = self.inline_data.len() as u64;
        self.inline_data.push(words);
        self.meta.push(meta);
        handle
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum HeapIntrinsic {
    HeapPack,
    HeapUnpack,
    OwnedPack,
    OwnedUnpack,
}

pub(super) fn classify_heap_intrinsic(name: &str) -> Option<HeapIntrinsic> {
    if name.starts_with("__cel_heap_wire_pack_") {
        Some(HeapIntrinsic::HeapPack)
    } else if name.starts_with("__cel_heap_wire_unpack_") {
        Some(HeapIntrinsic::HeapUnpack)
    } else if name.starts_with("__cel_owned_pack_") {
        Some(HeapIntrinsic::OwnedPack)
    } else if name.starts_with("__cel_owned_unpack_") {
        Some(HeapIntrinsic::OwnedUnpack)
    } else {
        None
    }
}

/// Pack `n_slots` from `ctx.vec_tmp[..n_slots]` into a new invocation-local cell.
/// Returns cell handle (u64); sets `ctx.fault = FAULT_MEMORY` on quota exceeded.
pub(super) extern "C" fn jit_heap_pack(
    ctx: *mut JitContext,
    n_slots: u32,
    owned: u8,
) -> u64 {
    let ctx = unsafe { &mut *ctx };
    ctx.sync_pure_heap_bytes();
    let was_pure = ctx.heap_pure_prefix == ctx.heap_cells_len;
    ctx.heap_cells.sync_len(ctx.heap_cells_len as usize, ctx.heap_pure_prefix as usize);
    let len = n_slots as usize;
    let wide = len > INLINE_WORDS;
    let extra = 33usize + if wide { len * size_of::<u64>() } else { 0 };
    let next = ctx.heap_bytes.saturating_add(extra);
    if next > ctx.max_memory_bytes {
        ctx.fault = FAULT_MEMORY;
        return 0;
    }
    ctx.heap_bytes = next;
    let (words, meta) = if wide {
        let start = ctx.heap_cell_words.len();
        ctx.heap_cell_words.extend_from_slice(&ctx.vec_tmp[..len]);
        (
            [start as u64, len as u64, 0, 0],
            if owned != 0 { META_WIDE_OWNED } else { META_WIDE_HEAP },
        )
    } else {
        let mut w = [0u64; INLINE_WORDS];
        w[..len].copy_from_slice(&ctx.vec_tmp[..len]);
        (w, if owned != 0 { META_INLINE_OWNED } else { META_INLINE_HEAP })
    };
    let handle = ctx.heap_cells.push_raw(words, meta);
    ctx.heap_inline_ptr = ctx.heap_cells.inline_data.as_mut_ptr();
    ctx.heap_meta_ptr = ctx.heap_cells.meta.as_mut_ptr();
    let new_len = ctx.heap_cells.inline_data.len() as u64;
    let new_cap = ctx
        .heap_cells
        .inline_data
        .capacity()
        .min(ctx.heap_cells.meta.capacity()) as u64;
    ctx.heap_cells_len = new_len;
    ctx.heap_cells_cap = new_cap;
    ctx.heap_pure_base_len = new_len;
    if was_pure && !wide && owned == 0 {
        ctx.heap_pure_prefix = new_len;
        let mem_room = (ctx.max_memory_bytes.saturating_sub(ctx.heap_bytes).saturating_sub(65536) / 33) as u64;
        ctx.heap_pure_cap = new_cap.min(new_len.saturating_add(mem_room));
    } else {
        ctx.heap_pure_cap = 0;
    }
    handle
}

/// Unpack cell `handle` into `ctx.vec_tmp[..len]`.
/// Returns `0` (`Ok`) on success, or `1` (`Err`) with an error text handle in
/// `ctx.vec_tmp[0]` if the handle is invalid or has the wrong carrier kind.
/// Pack a 16-byte compact cons cell `[head, tail_handle]` into `ctx.heap_cells.cons_data`.
/// Returns `CONS_HANDLE_BIT | byte_off`; sets `ctx.fault = FAULT_MEMORY` on quota exceeded.
pub(super) extern "C" fn jit_cons_pack(
    ctx: *mut JitContext,
    head: u64,
    tail_handle: u64,
) -> u64 {
    let ctx = unsafe { &mut *ctx };
    ctx.sync_pure_heap_bytes();
    let next = ctx.heap_bytes.saturating_add(16);
    if next > ctx.max_memory_bytes {
        ctx.fault = FAULT_MEMORY;
        return CONS_HANDLE_BIT;
    }
    if ctx.heap_cells.cons_data.capacity() == 0 {
        ctx.heap_cells.cons_data.reserve(64);
        ctx.heap_cells.cons_data.push([0, 0]);
    } else {
        ctx.heap_cells.sync_cons_len(ctx.cons_bytes_len as usize);
        if ctx.heap_cells.cons_data.is_empty() {
            ctx.heap_cells.cons_data.push([0, 0]);
        }
        if ctx.heap_cells.cons_data.len() == ctx.heap_cells.cons_data.capacity() {
            let cap = ctx.heap_cells.cons_data.capacity();
            ctx.heap_cells.cons_data.reserve(cap);
        }
    }
    let idx = ctx.heap_cells.cons_data.len();
    ctx.heap_cells.cons_data.push([head, tail_handle]);
    ctx.heap_bytes = next;
    let byte_off = (idx as u64) << 4;
    let new_bytes_len = byte_off + 16;
    ctx.cons_cells_ptr = ctx.heap_cells.cons_data.as_mut_ptr();
    ctx.cons_bytes_len = new_bytes_len;
    ctx.cons_bytes_base = new_bytes_len;
    let phys_bytes = (ctx.heap_cells.cons_data.capacity() as u64) << 4;
    let mem_room = (ctx.max_memory_bytes.saturating_sub(ctx.heap_bytes).saturating_sub(65536) as u64) & !15u64;
    ctx.cons_bytes_cap = phys_bytes.min(new_bytes_len.saturating_add(mem_room));
    CONS_HANDLE_BIT | byte_off
}

pub(super) extern "C" fn jit_heap_unpack(
    ctx: *mut JitContext,
    handle: u64,
    expect_owned: u8,
    clone_shape_id: u32,
) -> u8 {
    let ctx = unsafe { &mut *ctx };
    if (handle & CONS_HANDLE_BIT) != 0 {
        if expect_owned != 0 {
            let err_id = ctx.texts.len() as u64;
            ctx.texts.push("wrong heap handle kind".into());
            ctx.vec_tmp[0] = err_id;
            return 1;
        }
        let byte_off = handle ^ CONS_HANDLE_BIT;
        if byte_off >= ctx.cons_bytes_len || (byte_off & 15) != 0 {
            let err_id = ctx.texts.len() as u64;
            ctx.texts.push("invalid heap handle".into());
            ctx.vec_tmp[0] = err_id;
            return 1;
        }
        let words = if byte_off == 0 {
            [0u64, 0u64]
        } else {
            ctx.heap_cells.sync_cons_len(ctx.cons_bytes_len as usize);
            ctx.heap_cells.cons_data[(byte_off >> 4) as usize]
        };
        ctx.vec_tmp[0] = u64::from(byte_off != 0);
        ctx.vec_tmp[1] = words[0];
        ctx.vec_tmp[2] = words[1];
        if clone_shape_id != u32::MAX {
            let plan = unsafe { &(&*ctx.clone_plans)[clone_shape_id as usize] };
            let mut copy = [ctx.vec_tmp[0], ctx.vec_tmp[1], ctx.vec_tmp[2]];
            if !super::deep_clone_slots(ctx, plan, &mut copy) {
                return 0;
            }
            ctx.vec_tmp[..3].copy_from_slice(&copy);
        }
        return 0;
    }
    ctx.heap_cells.sync_len(ctx.heap_cells_len as usize, ctx.heap_pure_prefix as usize);
    let idx = handle as usize;
    let Some(&meta) = ctx.heap_cells.meta.get(idx) else {
        let err_id = ctx.texts.len() as u64;
        ctx.texts.push("invalid heap handle".into());
        ctx.vec_tmp[0] = err_id;
        return 1;
    };
    let is_owned = (meta & 1) != 0;
    if is_owned != (expect_owned != 0) {
        let err_id = ctx.texts.len() as u64;
        ctx.texts.push("wrong heap handle kind".into());
        ctx.vec_tmp[0] = err_id;
        return 1;
    }
    let words = ctx.heap_cells.inline_data[idx];
    let len = if meta >= META_WIDE_HEAP {
        let start = words[0] as usize;
        let n = words[1] as usize;
        ctx.vec_tmp[..n].copy_from_slice(&ctx.heap_cell_words[start..start + n]);
        n
    } else {
        let n = ctx.vec_tmp.len().min(INLINE_WORDS);
        ctx.vec_tmp[..n].copy_from_slice(&words[..n]);
        n
    };
    if clone_shape_id != u32::MAX {
        let plan = unsafe { &(&*ctx.clone_plans)[clone_shape_id as usize] };
        let mut copy = [0u64; INLINE_WORDS];
        if len <= INLINE_WORDS {
            copy[..len].copy_from_slice(&ctx.vec_tmp[..len]);
            if !super::deep_clone_slots(ctx, plan, &mut copy[..len]) {
                return 0;
            }
            ctx.vec_tmp[..len].copy_from_slice(&copy[..len]);
        } else {
            let mut wide = ctx.vec_tmp[..len].to_vec();
            if !super::deep_clone_slots(ctx, plan, &mut wide) {
                return 0;
            }
            ctx.vec_tmp[..len].copy_from_slice(&wide);
        }
    }
    0
}

/// Rewind `heap_cells` (including wide cells in `heap_cell_words` and compact `cons_data`)
/// and `host_cells` back to entry watermarks on exit of a function proven not to escape
/// any `Heap` / `Owned` handles through its parameters or active return arm.
pub(super) extern "C" fn jit_heap_rewind(
    ctx: *mut JitContext,
    saved_len: u64,
    saved_cons_bytes: u64,
    saved_host_len: u64,
) {
    let ctx = unsafe { &mut *ctx };
    ctx.sync_pure_heap_bytes();
    ctx.peak_heap_bytes = ctx.peak_heap_bytes.max(ctx.heap_bytes);
    if saved_cons_bytes >= 16 && saved_cons_bytes < ctx.cons_bytes_len {
        let freed_cons = (ctx.cons_bytes_len - saved_cons_bytes) as usize;
        ctx.heap_bytes = ctx.heap_bytes.saturating_sub(freed_cons);
        ctx.cons_bytes_len = saved_cons_bytes;
        ctx.cons_bytes_base = saved_cons_bytes;
        let target_elems = (saved_cons_bytes >> 4) as usize;
        if target_elems < ctx.heap_cells.cons_data.len() {
            ctx.heap_cells.cons_data.truncate(target_elems);
        }
        if ctx.heap_cells.cons_data.capacity() > 0 {
            let phys_bytes = (ctx.heap_cells.cons_data.capacity() as u64) << 4;
            let mem_room = (ctx.max_memory_bytes.saturating_sub(ctx.heap_bytes).saturating_sub(65536) as u64) & !15u64;
            ctx.cons_bytes_cap = phys_bytes.min(saved_cons_bytes.saturating_add(mem_room));
        }
    }
    if saved_len < ctx.heap_cells_len {
        ctx.heap_cells.sync_len(ctx.heap_cells_len as usize, ctx.heap_pure_prefix as usize);
        let saved_idx = saved_len as usize;
        if !ctx.heap_cell_words.is_empty() && saved_idx < ctx.heap_cells.meta.len() {
            let mut first_wide_word_off = None;
            for idx in saved_idx..ctx.heap_cells.meta.len() {
                if matches!(ctx.heap_cells.meta[idx], META_WIDE_HEAP | META_WIDE_OWNED) {
                    first_wide_word_off = Some(ctx.heap_cells.inline_data[idx][0] as usize);
                    break;
                }
            }
            if let Some(saved_words) = first_wide_word_off {
                if saved_words < ctx.heap_cell_words.len() {
                    let freed_word_bytes = (ctx.heap_cell_words.len() - saved_words)
                        .saturating_mul(std::mem::size_of::<u64>());
                    ctx.heap_bytes = ctx.heap_bytes.saturating_sub(freed_word_bytes);
                    ctx.heap_cell_words.truncate(saved_words);
                }
            }
        }
        let freed = (ctx.heap_cells_len - saved_len) as usize;
        ctx.heap_bytes = ctx.heap_bytes.saturating_sub(freed.saturating_mul(33));
        ctx.heap_cells_len = saved_len;
        ctx.heap_pure_prefix = ctx.heap_pure_prefix.min(saved_len);
        ctx.heap_pure_base_len = ctx.heap_pure_base_len.min(saved_len);
        if saved_idx < ctx.heap_cells.inline_data.len() {
            ctx.heap_cells.inline_data.truncate(saved_idx);
        }
        if saved_idx < ctx.heap_cells.meta.len() {
            ctx.heap_cells.meta.truncate(saved_idx);
        }
        if ctx.heap_pure_prefix == saved_len && ctx.heap_cells.inline_data.capacity() > 0 {
            let phys = ctx.heap_cells.inline_data.capacity().min(ctx.heap_cells.meta.capacity()) as u64;
            let mem_room = (ctx.max_memory_bytes.saturating_sub(ctx.heap_bytes).saturating_sub(65536) / 33) as u64;
            ctx.heap_pure_cap = phys.min(saved_len.saturating_add(mem_room));
        } else {
            ctx.heap_pure_cap = 0;
        }
    }
    let saved_host = saved_host_len as usize;
    if saved_host < ctx.host_cells_len {
        let freed_host = ctx.host_cells_len - saved_host;
        ctx.heap_bytes = ctx.heap_bytes.saturating_sub(freed_host.saturating_mul(24));
        ctx.host_cells_len = saved_host;
        if saved_host < ctx.host_cells.len() {
            ctx.host_cells.truncate(saved_host);
        }
        ctx.host_cells_ptr = ctx.host_cells.as_mut_ptr();
        if !ctx.host_vm_cells.is_empty() {
            ctx.host_vm_cells.retain(|&k, _| k < saved_host);
        }
    }
    ctx.invalidate_lazy_host_vm_cells(ctx.host_cells_len);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sync_len_preserves_general_inline_owned_meta_and_rezeroes_pure_prefix() {
        let mut cells = Cells::empty();
        cells.inline_data.reserve_exact(16);
        cells.meta.reserve_exact(16);

        // Simulate a pooled context whose spare capacity contains stale META_INLINE_OWNED (1)
        // bytes from a prior invocation, then cleared (`len == 0`).
        unsafe {
            std::ptr::write_bytes(cells.meta.as_mut_ptr(), META_INLINE_OWNED, 16);
            // Pretend JIT initialized 4 pure-prefix slots (0..4) without writing meta,
            // and 2 general inline slots (4..6) with slot 4 = META_INLINE_OWNED, slot 5 = META_INLINE_HEAP.
            cells.meta.as_mut_ptr().add(4).write(META_INLINE_OWNED);
            cells.meta.as_mut_ptr().add(5).write(META_INLINE_HEAP);
        }
        cells.sync_len(6, 4);
        assert_eq!(cells.inline_data.len(), 6);
        assert_eq!(cells.meta.len(), 6);
        assert_eq!(&cells.meta[..4], &[META_INLINE_HEAP; 4]);
        assert_eq!(cells.meta[4], META_INLINE_OWNED);
        assert_eq!(cells.meta[5], META_INLINE_HEAP);
    }

    #[test]
    fn sync_len_does_not_overwrite_owned_meta_when_pure_prefix_is_zero() {
        let mut cells = Cells::empty();
        cells.inline_data.reserve_exact(8);
        cells.meta.reserve_exact(8);
        unsafe {
            cells.meta.as_mut_ptr().add(0).write(META_INLINE_OWNED);
            cells.meta.as_mut_ptr().add(1).write(META_INLINE_OWNED);
            cells.meta.as_mut_ptr().add(2).write(META_INLINE_HEAP);
        }
        cells.sync_len(3, 0);
        assert_eq!(&cells.meta[..3], &[META_INLINE_OWNED, META_INLINE_OWNED, META_INLINE_HEAP]);
    }
}
