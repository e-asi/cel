//! Managed `String` (`Text` / `HeapText`) arena runtime helpers for Tier 1 Cranelift JIT.
//!
//! String handles are `u64`:
//! - Bit 63 set (`CONST_TEXT_TAG`): immutable index into `CompiledProgram::const_texts` (zero-copy).
//! - Bit 63 clear: mutable index into `JitContext::texts` (dropped with `JitContext`).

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
    let Some(src_len) = ctx.texts.get(handle as usize).map(String::len) else {
        ctx.fault = FAULT_INVALID_VALUE;
        return 0;
    };
    if !precheck_mem(ctx, src_len) {
        return 0;
    }
    let cloned = ctx.texts[handle as usize].clone();
    if !check_mem(ctx, cloned.capacity()) {
        return 0;
    }
    let id = ctx.texts.len() as u64;
    ctx.texts.push(cloned);
    id
}

pub(super) extern "C" fn jit_text_len(ctx: *mut JitContext, handle: u64) -> u64 {
    let ctx = unsafe { &*ctx };
    resolve_str(ctx, handle).map_or(0, |s| s.len() as u64)
}

pub(super) extern "C" fn jit_text_eq(ctx: *mut JitContext, left: u64, right: u64) -> u8 {
    let ctx = unsafe { &*ctx };
    if left == right {
        return u8::from(resolve_str(ctx, left).is_some());
    }
    if (left & right & CONST_TEXT_TAG) != 0 {
        return 0;
    }
    match (resolve_str(ctx, left), resolve_str(ctx, right)) {
        (Some(a), Some(b)) => u8::from(a == b),
        _ => 0,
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
        let pair: Option<(&mut String, &str)> = if right & CONST_TEXT_TAG != 0 {
            let pool = unsafe { ctx.const_texts.as_ref() };
            ctx.texts.get_mut(idx).zip(pool.and_then(|p| p.get((right & !CONST_TEXT_TAG) as usize)).map(String::as_str))
        } else if right & BORROWED_TEXT_TAG != 0 {
            let bidx = (right & !BORROWED_TEXT_TAG) as usize;
            let borrowed = ctx.borrowed_texts.get(..ctx.borrowed_texts_len).and_then(|s| s.get(bidx)).copied().map(|bt| {
                if bt.len == 0 { "" } else { unsafe { std::str::from_utf8_unchecked(std::slice::from_raw_parts(bt.ptr, bt.len)) } }
            });
            ctx.texts.get_mut(idx).zip(borrowed)
        } else {
            ctx.texts.get_disjoint_mut([idx, right as usize]).ok()
                .map(|[dst, src]| (dst, src.as_str()))
        };
        let Some((dst, suffix)) = pair else { ctx.fault = FAULT_INVALID_VALUE; return 0; };
        if suffix.len() > limit.saturating_sub(dst.len()) || dst.len() > limit {
            ctx.fault = FAULT_INVALID_VALUE;
            return 0;
        }
        let old_cap = dst.capacity();
        let needed_grow = (dst.len() + suffix.len()).saturating_sub(old_cap);
        if needed_grow > 0 && ctx.max_memory_bytes != usize::MAX {
            let projected = ctx.heap_bytes.saturating_add(needed_grow);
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
        let extra = dst.capacity() - old_cap;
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
    let Some(mut out) = try_alloc_string(ctx, total) else { return 0; };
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
        if let Some(dst) = ctx.texts.get_mut(handle as usize) {
            ctx.text_fast_handle = handle;
            ctx.text_fast_ptr = unsafe { dst.as_mut_vec().as_mut_ptr() };
            ctx.text_fast_len = dst.len() as u64;
            ctx.text_fast_cap = dst.capacity().min(max_heap_bytes()) as u64;
        }
        return handle;
    }
    let index = left as usize;
    let Some(dst) = ctx.texts.get_mut(index) else { ctx.fault = FAULT_INVALID_VALUE; return 0; };
    let len = dst.len();
    let new_len = len + suffix.len();
    if new_len > max_heap_bytes() { ctx.fault = FAULT_INVALID_VALUE; return 0; }
    ctx.string_key_cache[index % super::map::KEY_CACHE_SIZE] = None;
    let capacity = dst.capacity();
    if capacity - len >= bytes.len() {
        // The spare allocation holds the full word. Only the literal's valid
        // prefix becomes part of the string; subsequent appends overwrite the rest.
        unsafe {
            let buffer = dst.as_mut_vec();
            buffer.as_mut_ptr().add(len).cast::<[u8; 8]>().write(bytes);
            buffer.set_len(new_len);
        }
    } else {
        if dst.try_reserve(suffix.len()).is_err() {
            ctx.fault = FAULT_MEMORY;
            return 0;
        }
        dst.push_str(suffix);
        let extra = dst.capacity() - capacity;
        if extra != 0 && !check_mem(ctx, extra) { return 0; }
    }
    if let Some(dst) = ctx.texts.get_mut(index) {
        ctx.text_fast_handle = left;
        ctx.text_fast_ptr = unsafe { dst.as_mut_vec().as_mut_ptr() };
        ctx.text_fast_len = dst.len() as u64;
        ctx.text_fast_cap = dst.capacity().min(max_heap_bytes()) as u64;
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
