//! Flat per-context / per-actor `TermArena` (`ctx.term_nodes: ArenaVec<u64>`) + direct
//! zero-`Value` UCT v1 encoder/decoder, `iolist_size` / `iolist_to_binary`, and `term:eq`.
//!
//! Each boxed `Heap<Term>` node occupies 4 contiguous `u64` words `[shape_id, tag, w0, w1]` in
//! `ctx.term_nodes` and is referenced by handle `TERM_ARENA_BIT | node_idx` (`node_idx < u32::MAX`).
//! Because bit 63 is `0`, `TERM_ARENA_BIT | node_idx` never collides with `u64::MAX` (`Option<Heap<Term>>`
//! single-slot `None` sentinel, P0-3) or `CELL_HANDLE_TAG` (`1 << 63`).

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, OnceLock};

use celc_mir::atom::AtomId;
use celc_mir::sum_layout::MAX_ATOM_BYTES;

use super::arena::{Arena, ArenaVec};
use super::{
    FAULT_MEMORY, JitContext, ValueShape, binary, jit_safepoint, lookup_atom, map, text, vec,
};

pub(in crate::cranelift_jit) const TERM_ARENA_BIT: u64 = 1u64 << 62;
pub(in crate::cranelift_jit) const TERM_NODE_WORDS: usize = 4;
const MAGIC: &[u8; 4] = b"UCT\x01";

#[inline]
pub(in crate::cranelift_jit) fn is_term_arena_handle(handle: u64) -> bool {
    (handle & (3u64 << 62)) == TERM_ARENA_BIT
}

#[inline]
pub(in crate::cranelift_jit) fn push_term_node(
    ctx: &mut JitContext,
    shape_id: u32,
    words: [u64; 3],
) -> Option<u64> {
    let node_idx = ctx.term_nodes.len() / TERM_NODE_WORDS;
    if node_idx >= (u32::MAX - 1) as usize {
        return None;
    }
    if ctx.term_nodes.len() + TERM_NODE_WORDS > ctx.term_nodes.capacity() {
        let extra = ctx.term_nodes.len().max(16);
        if ctx.term_nodes.try_reserve(extra).is_err() {
            return None;
        }
    }
    ctx.term_nodes.push(u64::from(shape_id));
    ctx.term_nodes.push(words[0]);
    ctx.term_nodes.push(words[1]);
    ctx.term_nodes.push(words[2]);
    ctx.sync_term_nodes_view();
    Some(TERM_ARENA_BIT | (node_idx as u64))
}

#[inline]
pub(in crate::cranelift_jit) fn read_term_node(
    ctx: &JitContext,
    handle: u64,
) -> Option<(u32, [u64; 3])> {
    if is_term_arena_handle(handle) {
        let idx = (handle & !TERM_ARENA_BIT) as usize;
        let base = idx.checked_mul(TERM_NODE_WORDS)?;
        let s = ctx.term_nodes.get(base..base + TERM_NODE_WORDS)?;
        return Some((s[0] as u32, [s[1], s[2], s[3]]));
    }
    let words = super::host_heap::read_local_term(ctx, handle)?;
    let cell = unsafe { *ctx.host_cells_ptr.add(handle as usize) };
    Some(((cell.meta >> 32) as u32, words))
}

pub(in crate::cranelift_jit) fn term_node_bytes(
    ctx: &JitContext,
    handle: u64,
    depth: usize,
) -> Option<usize> {
    if depth > celc_mir::sum_layout::max_type_depth() {
        return None;
    }
    let (_, [tag, w0, _]) = read_term_node(ctx, handle)?;
    let mut total = 32usize;
    match tag {
        6 => {
            total = total.saturating_add(text::resolve_len_and_cap(ctx, w0)?.1);
        }
        7 => {
            total = total.saturating_add(binary::binary_slice(ctx, w0 as usize)?.len());
        }
        8 | 9 => {
            let v_idx = w0 as usize;
            let v = ctx.vecs.get(v_idx)?;
            let vlen = ctx.vec_headers.get(v_idx).map_or(v.len(), |h| h.len as usize);
            let slice = v.data.as_slice().get(..vlen)?;
            let handles: Vec<u64> = slice.to_vec();
            for ch in handles {
                total = total.saturating_add(term_node_bytes(ctx, ch, depth + 1)?);
            }
        }
        10 => {
            let children: Vec<u64> = match ctx.maps.get(w0 as usize)? {
                map::JitMap::Scalar { entries, .. } => entries.iter().map(|(_, &v)| v).collect(),
                map::JitMap::ScalarPersistent { entries, .. } => {
                    entries.iter().map(|&(_, v)| v).collect()
                }
                _ => return None,
            };
            for ch in children {
                total = total.saturating_add(16usize.saturating_add(term_node_bytes(ctx, ch, depth + 1)?));
            }
        }
        _ => {}
    }
    Some(total)
}

fn default_atom_ids() -> Option<[AtomId; 6]> {
    static DEFAULT_IDS: OnceLock<[AtomId; 6]> = OnceLock::new();
    if let Some(ids) = DEFAULT_IDS.get() {
        return Some(*ids);
    }
    let ids = [
        AtomId::try_intern("nil").ok()?,
        AtomId::try_intern("true").ok()?,
        AtomId::try_intern("false").ok()?,
        AtomId::try_intern("ok").ok()?,
        AtomId::try_intern("error").ok()?,
        AtomId::try_intern("undefined").ok()?,
    ];
    let _ = DEFAULT_IDS.set(ids);
    Some(ids)
}

#[inline]
fn resolve_default_atom(name: &[u8], defaults: &[AtomId; 6]) -> Option<AtomId> {
    match name {
        b"nil" => Some(defaults[0]),
        b"true" => Some(defaults[1]),
        b"false" => Some(defaults[2]),
        b"ok" => Some(defaults[3]),
        b"error" => Some(defaults[4]),
        b"undefined" => Some(defaults[5]),
        _ => None,
    }
}

fn write_codec_err(ctx: &mut JitContext, msg: &str) -> Result<(), u8> {
    if !map::check_mem(ctx, msg.len()) {
        return Err(FAULT_MEMORY as u8);
    }
    let th = ctx.texts.push_str_slice(msg);
    ctx.ret_slots[0] = 1;
    ctx.ret_slots[1] = th;
    for s in ctx.ret_slots.iter_mut().skip(2) {
        *s = 0;
    }
    Ok(())
}

/// Arbitrary-depth direct UCT v1 encoder from `JitContext` / `TermArena`.
/// Returns `None` only if an imported non-local `host_vm_cells` node or `JitMap::Host` is encountered,
/// allowing seamless fallback to `Prepared::execute_lazy`.
pub(in crate::cranelift_jit) fn try_encode_uct_arena(
    ctx: &mut JitContext,
    root_words: [u64; 3],
) -> Option<Result<(), u8>> {
    let max_bytes = celc_mir::codecs::max_codec_bytes();
    let max_depth = celc_mir::sum_layout::max_type_depth();
    let max_nodes = celc_mir::value_wire::max_wire_nodes();

    enum EncAbort {
        Fallback,
        CodecErr(&'static str),
    }

    #[allow(clippy::too_many_arguments)]
    fn encode_rec(
        ctx: &JitContext,
        words: [u64; 3],
        depth: usize,
        nodes: &mut usize,
        max_bytes: usize,
        max_depth: usize,
        max_nodes: usize,
        out: &mut Vec<u8>,
    ) -> Result<(), EncAbort> {
        if depth > max_depth {
            return Err(EncAbort::CodecErr("Term exceeds maximum nesting depth"));
        }
        *nodes += 1;
        if *nodes > max_nodes {
            return Err(EncAbort::CodecErr("Term exceeds maximum node budget"));
        }
        if out.len() >= max_bytes {
            return Err(EncAbort::CodecErr("encoded Term exceeds codec byte limit"));
        }
        let [tag, w0, w1] = words;
        let Ok(tag_u8) = u8::try_from(tag) else {
            return Err(EncAbort::CodecErr("invalid Term tag"));
        };
        out.push(tag_u8);
        match tag_u8 {
            0 => {}
            1 => out.push(u8::from(w0 != 0)),
            2..=4 => out.extend_from_slice(&w0.to_le_bytes()),
            5 => {
                let atom = lookup_atom(w0).ok_or(EncAbort::Fallback)?;
                let b = atom.as_bytes();
                if b.len() > MAX_ATOM_BYTES {
                    return Err(EncAbort::CodecErr("Term atom exceeds 255 bytes"));
                }
                let plen = u32::try_from(b.len()).map_err(|_| EncAbort::CodecErr("Term content too large"))?;
                if out.len().saturating_add(4 + b.len()) > max_bytes {
                    return Err(EncAbort::CodecErr("encoded Term exceeds codec byte limit"));
                }
                out.extend_from_slice(&plen.to_le_bytes());
                out.extend_from_slice(b);
            }
            6 => {
                let b = text::resolve_str(ctx, w0).ok_or(EncAbort::Fallback)?.as_bytes();
                let plen = u32::try_from(b.len()).map_err(|_| EncAbort::CodecErr("Term content too large"))?;
                if out.len().saturating_add(4 + b.len()) > max_bytes {
                    return Err(EncAbort::CodecErr("encoded Term exceeds codec byte limit"));
                }
                out.extend_from_slice(&plen.to_le_bytes());
                out.extend_from_slice(b);
            }
            7 => {
                let b_idx = w0 as usize;
                let b: &[u8] = if ctx.bins_len_dirty
                    && b_idx < ctx.binary_caps.len()
                    && ctx.binary_caps[b_idx] != 0
                    && b_idx < ctx.binary_headers.len()
                {
                    let hdr = ctx.binary_headers[b_idx];
                    if hdr.ptr.is_null() {
                        &[]
                    } else {
                        unsafe { std::slice::from_raw_parts(hdr.ptr, hdr.len as usize) }
                    }
                } else {
                    binary::binary_slice(ctx, b_idx).ok_or(EncAbort::Fallback)?
                };
                let plen = u32::try_from(b.len()).map_err(|_| EncAbort::CodecErr("Term content too large"))?;
                if out.len().saturating_add(4 + b.len()) > max_bytes {
                    return Err(EncAbort::CodecErr("encoded Term exceeds codec byte limit"));
                }
                out.extend_from_slice(&plen.to_le_bytes());
                out.extend_from_slice(b);
            }
            8 | 9 => {
                let v_idx = w0 as usize;
                let v = ctx.vecs.get(v_idx).ok_or(EncAbort::Fallback)?;
                if v.elem_slots != 1 {
                    return Err(EncAbort::Fallback);
                }
                let vlen = ctx.vec_headers.get(v_idx).map_or(v.len(), |h| h.len as usize);
                let count = u32::try_from(vlen).map_err(|_| EncAbort::CodecErr("Term container length overflow"))?;
                if out.len().saturating_add(4) > max_bytes {
                    return Err(EncAbort::CodecErr("encoded Term exceeds codec byte limit"));
                }
                out.extend_from_slice(&count.to_le_bytes());
                let slice = v.data.as_slice().get(..vlen).ok_or(EncAbort::Fallback)?;
                for &ch in slice {
                    let (_, cw) = read_term_node(ctx, ch).ok_or(EncAbort::Fallback)?;
                    encode_rec(ctx, cw, depth + 1, nodes, max_bytes, max_depth, max_nodes, out)?;
                }
            }
            10 => {
                let m = ctx.maps.get(w0 as usize).ok_or(EncAbort::Fallback)?;
                let pairs: Vec<(u64, u64)> = match m {
                    map::JitMap::Scalar { entries, .. } => entries.iter().map(|(&k, &v)| (k, v)).collect(),
                    map::JitMap::ScalarPersistent { entries, .. } => entries.iter().copied().collect(),
                    _ => return Err(EncAbort::Fallback),
                };
                let count = u32::try_from(pairs.len()).map_err(|_| EncAbort::CodecErr("Term container length overflow"))?;
                if out.len().saturating_add(4) > max_bytes {
                    return Err(EncAbort::CodecErr("encoded Term exceeds codec byte limit"));
                }
                out.extend_from_slice(&count.to_le_bytes());
                for (k_raw, ch) in pairs {
                    *nodes += 1;
                    if *nodes > max_nodes {
                        return Err(EncAbort::CodecErr("Term exceeds maximum node budget"));
                    }
                    let atom = lookup_atom(k_raw).ok_or(EncAbort::Fallback)?;
                    let b = atom.as_bytes();
                    if b.len() > MAX_ATOM_BYTES {
                        return Err(EncAbort::CodecErr("Term atom exceeds 255 bytes"));
                    }
                    let plen = u32::try_from(b.len()).map_err(|_| EncAbort::CodecErr("Term content too large"))?;
                    if out.len().saturating_add(5 + b.len()) > max_bytes {
                        return Err(EncAbort::CodecErr("encoded Term exceeds codec byte limit"));
                    }
                    out.push(5);
                    out.extend_from_slice(&plen.to_le_bytes());
                    out.extend_from_slice(b);
                    let (_, cw) = read_term_node(ctx, ch).ok_or(EncAbort::Fallback)?;
                    encode_rec(ctx, cw, depth + 1, nodes, max_bytes, max_depth, max_nodes, out)?;
                }
            }
            11 => {
                let n = i8::try_from(w0 as i64).map_err(|_| EncAbort::CodecErr("narrow Term integer out of range"))?;
                out.extend_from_slice(&n.to_le_bytes());
            }
            12 => {
                let n = u8::try_from(w0).map_err(|_| EncAbort::CodecErr("narrow Term integer out of range"))?;
                out.extend_from_slice(&n.to_le_bytes());
            }
            13 => {
                let n = i16::try_from(w0 as i64).map_err(|_| EncAbort::CodecErr("narrow Term integer out of range"))?;
                out.extend_from_slice(&n.to_le_bytes());
            }
            14 => {
                let n = u16::try_from(w0).map_err(|_| EncAbort::CodecErr("narrow Term integer out of range"))?;
                out.extend_from_slice(&n.to_le_bytes());
            }
            15 => {
                let n = i32::try_from(w0 as i64).map_err(|_| EncAbort::CodecErr("narrow Term integer out of range"))?;
                out.extend_from_slice(&n.to_le_bytes());
            }
            16 => {
                let n = u32::try_from(w0).map_err(|_| EncAbort::CodecErr("narrow Term integer out of range"))?;
                out.extend_from_slice(&n.to_le_bytes());
            }
            17 | 18 => {
                out.extend_from_slice(&w0.to_le_bytes());
                out.extend_from_slice(&w1.to_le_bytes());
            }
            19 => out.extend_from_slice(&(w0 as u32).to_le_bytes()),
            20 => {
                let c = u32::try_from(w0)
                    .ok()
                    .and_then(char::from_u32)
                    .ok_or(EncAbort::CodecErr("invalid Unicode scalar in Term char"))?;
                out.extend_from_slice(&u32::from(c).to_le_bytes());
            }
            _ => return Err(EncAbort::CodecErr("invalid Term tag or payload")),
        }
        if out.len() > max_bytes {
            return Err(EncAbort::CodecErr("encoded Term exceeds codec byte limit"));
        }
        Ok(())
    }

    super::host_heap::sync_host_cells_len(ctx);
    let mut out = Vec::with_capacity(64);
    out.extend_from_slice(MAGIC);
    let mut nodes = 0usize;
    match encode_rec(ctx, root_words, 0, &mut nodes, max_bytes, max_depth, max_nodes, &mut out) {
        Ok(()) => {
            let total_len = out.len();
            if !map::check_mem(ctx, total_len) {
                return Some(Err(FAULT_MEMORY as u8));
            }
            let view = if total_len <= binary::INLINE_BIN_CAP {
                let mut buf = [0u8; binary::INLINE_BIN_CAP];
                buf[..total_len].copy_from_slice(&out);
                binary::CowBinary::Inline {
                    len: total_len as u8,
                    buf,
                }
            } else {
                binary::CowBinary::from_vec(out)
            };
            let Some(bin_h) = binary::push_view(ctx, view) else {
                return Some(Err(FAULT_MEMORY as u8));
            };
            ctx.ret_slots[0] = 0;
            ctx.ret_slots[1] = bin_h;
            ctx.slice_fuel -= 1 + (nodes as i64) + (total_len as i64 >> 6);
            if ctx.slice_fuel <= 0 {
                let st = jit_safepoint(ctx);
                if st != 0 {
                    return Some(Err(st));
                }
            }
            Some(Ok(()))
        }
        Err(EncAbort::Fallback) => None,
        Err(EncAbort::CodecErr(msg)) => Some(write_codec_err(ctx, msg)),
    }
}

/// Arbitrary-depth direct UCT v1 decoder into `TermArena` (`ctx.term_nodes`), `ctx.vecs`, `ctx.maps`,
/// `ctx.texts`, and zero-copy `CowBinary::slice_view` (`ctx.binaries`).
pub(in crate::cranelift_jit) fn try_decode_uct_arena(
    ctx: &mut JitContext,
    bin_handle: u64,
    allowed_vec_handle: Option<u64>,
    term_shape_id: u32,
) -> Option<Result<(), u8>> {
    let max_bytes = celc_mir::codecs::max_codec_bytes();
    let max_depth = celc_mir::sum_layout::max_type_depth();
    let max_nodes = celc_mir::value_wire::max_wire_nodes();

    binary::sync_binary_len(ctx, bin_handle as usize);
    let src_bin = ctx.binaries.get(bin_handle as usize)?.clone();
    let raw = src_bin.as_slice();
    if raw.len() > max_bytes {
        return Some(write_codec_err(ctx, "Term exceeds codec byte budget"));
    }
    let Some(payload_bytes) = raw.strip_prefix(MAGIC) else {
        return Some(write_codec_err(ctx, "unknown Term format or version"));
    };

    let defaults = default_atom_ids()?;
    let mut extra_small: Vec<AtomId> = Vec::new();
    let mut extra_map: Option<HashMap<String, AtomId>> = None;
    if let Some(av_h) = allowed_vec_handle {
        let av_idx = av_h as usize;
        let av = ctx.vecs.get(av_idx)?;
        if av.elem_slots != 1 {
            return None;
        }
        let av_len = ctx.vec_headers.get(av_idx).map_or(av.len(), |h| h.len as usize);
        let slice = av.data.as_slice().get(..av_len)?;
        if av_len <= 8 {
            for &aid_raw in slice {
                extra_small.push(lookup_atom(aid_raw)?);
            }
        } else {
            let mut m = HashMap::with_capacity(av_len + 6);
            for d in defaults {
                m.insert(d.as_str().to_owned(), d);
            }
            for &aid_raw in slice {
                let a = lookup_atom(aid_raw)?;
                m.insert(a.as_str().to_owned(), a);
            }
            extra_map = Some(m);
        }
    }

    let resolve_atom = |bytes: &[u8]| -> Result<AtomId, &'static str> {
        if bytes.len() > MAX_ATOM_BYTES {
            return Err("Term atom exceeds 255 bytes");
        }
        let s = std::str::from_utf8(bytes).map_err(|_| "invalid UTF-8 in Term atom")?;
        if let Some(ref m) = extra_map {
            return m.get(s).copied().ok_or("Term atom outside allow-list");
        }
        if let Some(id) = resolve_default_atom(bytes, &defaults) {
            return Ok(id);
        }
        for &a in &extra_small {
            if a.as_str() == s {
                return Ok(a);
            }
        }
        Err("Term atom outside allow-list")
    };

    enum DecErr {
        Memory,
        Codec(&'static str),
    }

    fn take_n(raw: &[u8], cur: &mut usize, n: usize) -> Result<(usize, usize), DecErr> {
        let start = *cur;
        let end = start.checked_add(n).ok_or(DecErr::Codec("truncated Term bytes"))?;
        if end > raw.len() {
            return Err(DecErr::Codec("truncated Term bytes"));
        }
        *cur = end;
        Ok((start, end))
    }

    #[allow(clippy::too_many_arguments)]
    fn decode_rec<F: Fn(&[u8]) -> Result<AtomId, &'static str>>(
        ctx: &mut JitContext,
        src_bin: &binary::CowBinary,
        raw: &[u8],
        cur: &mut usize,
        resolve_atom: &F,
        term_shape_id: u32,
        depth: usize,
        nodes: &mut usize,
        max_depth: usize,
        max_nodes: usize,
    ) -> Result<[u64; 3], DecErr> {
        if depth > max_depth {
            return Err(DecErr::Codec("Term exceeds maximum nesting depth"));
        }
        *nodes += 1;
        if *nodes > max_nodes {
            return Err(DecErr::Codec("Term exceeds maximum node budget"));
        }
        let (ts, _) = take_n(raw, cur, 1)?;
        let tag = raw[ts];
        match tag {
            0 => Ok([0, 0, 0]),
            1 => {
                let (bs, _) = take_n(raw, cur, 1)?;
                let b = raw[bs];
                if b > 1 {
                    return Err(DecErr::Codec("invalid Term boolean"));
                }
                Ok([1, u64::from(b), 0])
            }
            2..=4 => {
                let (s, e) = take_n(raw, cur, 8)?;
                Ok([u64::from(tag), u64::from_le_bytes(raw[s..e].try_into().unwrap()), 0])
            }
            5 => {
                let (ls, le) = take_n(raw, cur, 4)?;
                let len = u32::from_le_bytes(raw[ls..le].try_into().unwrap()) as usize;
                let (bs, be) = take_n(raw, cur, len)?;
                let aid = resolve_atom(&raw[bs..be]).map_err(DecErr::Codec)?;
                Ok([5, aid.raw(), 0])
            }
            6 => {
                let (ls, le) = take_n(raw, cur, 4)?;
                let len = u32::from_le_bytes(raw[ls..le].try_into().unwrap()) as usize;
                let (bs, be) = take_n(raw, cur, len)?;
                let s = std::str::from_utf8(&raw[bs..be])
                    .map_err(|_| DecErr::Codec("invalid UTF-8 in Term string"))?;
                if len > 23 && !map::check_mem(ctx, len) {
                    return Err(DecErr::Memory);
                }
                let th = ctx.texts.push_str_slice(s);
                Ok([6, th, 0])
            }
            7 => {
                let (ls, le) = take_n(raw, cur, 4)?;
                let len = u32::from_le_bytes(raw[ls..le].try_into().unwrap()) as usize;
                let (bs, be) = take_n(raw, cur, len)?;
                if !map::check_mem(ctx, 24) {
                    return Err(DecErr::Memory);
                }
                // `raw` starts at offset 4 inside `src_bin` (after `MAGIC`).
                let sub = src_bin
                    .slice_view(4 + bs, 4 + be)
                    .ok_or(DecErr::Codec("truncated Term bytes"))?;
                let bh = binary::push_view(ctx, sub).ok_or(DecErr::Memory)?;
                Ok([7, bh, 0])
            }
            8 | 9 => {
                let (ls, le) = take_n(raw, cur, 4)?;
                let count = u32::from_le_bytes(raw[ls..le].try_into().unwrap()) as usize;
                if count > raw.len().saturating_sub(*cur) {
                    return Err(DecErr::Codec("truncated Term tree"));
                }
                if !map::check_mem(ctx, count.saturating_mul(40).saturating_add(32)) {
                    return Err(DecErr::Memory);
                }
                let mut handles = ArenaVec::with_capacity_in(count, Arena);
                for _ in 0..count {
                    let cw = decode_rec(
                        ctx,
                        src_bin,
                        raw,
                        cur,
                        resolve_atom,
                        term_shape_id,
                        depth + 1,
                        nodes,
                        max_depth,
                        max_nodes,
                    )?;
                    let ch = push_term_node(ctx, term_shape_id, cw).ok_or(DecErr::Memory)?;
                    handles.push(ch);
                }
                let max_len = celc_mir::sum_layout::max_container_items().max(count);
                let vec_h = vec::push_vec(
                    ctx,
                    vec::JitVec {
                        elem_slots: 1,
                        elem_shape_id: u32::MAX,
                        max_len,
                        capacity: count,
                        data: vec::VecStorage::Owned(handles),
                    },
                );
                Ok([u64::from(tag), vec_h, 0])
            }
            10 => {
                let (ls, le) = take_n(raw, cur, 4)?;
                let count = u32::from_le_bytes(raw[ls..le].try_into().unwrap()) as usize;
                if count.saturating_mul(2) > raw.len().saturating_sub(*cur) {
                    return Err(DecErr::Codec("truncated Term tree"));
                }
                if !map::check_mem(ctx, count.saturating_mul(56).saturating_add(64)) {
                    return Err(DecErr::Memory);
                }
                let mut hm = map::ScalarTable::new();
                if !hm.reserve_slots(count, 0, &mut ctx.heap_bytes, ctx.max_memory_bytes) {
                    return Err(DecErr::Memory);
                }
                let mut seen_large: Option<HashSet<u64>> = (count > 8).then(|| HashSet::with_capacity(count));
                let mut seen_small = [u64::MAX; 8];
                let mut seen_len = 0usize;

                for _ in 0..count {
                    *nodes += 1;
                    if *nodes > max_nodes {
                        return Err(DecErr::Codec("Term exceeds maximum node budget"));
                    }
                    let (kts, _) = take_n(raw, cur, 1)?;
                    if raw[kts] != 5 {
                        return Err(DecErr::Codec("Term Map needs distinct atom keys"));
                    }
                    let (kls, kle) = take_n(raw, cur, 4)?;
                    let klen = u32::from_le_bytes(raw[kls..kle].try_into().unwrap()) as usize;
                    let (kbs, kbe) = take_n(raw, cur, klen)?;
                    let key_atom = resolve_atom(&raw[kbs..kbe]).map_err(DecErr::Codec)?;
                    let kraw = key_atom.raw();
                    if let Some(ref mut set) = seen_large {
                        if !set.insert(kraw) {
                            return Err(DecErr::Codec("Term Map needs distinct atom keys"));
                        }
                    } else {
                        if seen_small[..seen_len].contains(&kraw) {
                            return Err(DecErr::Codec("Term Map needs distinct atom keys"));
                        }
                        seen_small[seen_len] = kraw;
                        seen_len += 1;
                    }
                    let cw = decode_rec(
                        ctx,
                        src_bin,
                        raw,
                        cur,
                        resolve_atom,
                        term_shape_id,
                        depth + 1,
                        nodes,
                        max_depth,
                        max_nodes,
                    )?;
                    let ch = push_term_node(ctx, term_shape_id, cw).ok_or(DecErr::Memory)?;
                    hm.insert(kraw, ch);
                }
                hm.sync_flat();
                let max_len = celc_mir::sum_layout::max_container_items().max(count);
                let map_h = ctx.push_map(map::JitMap::Scalar {
                    max_len,
                    val_shape_id: u32::MAX,
                    entries: Arc::new(hm),
                });
                Ok([10, map_h, 0])
            }
            11 => {
                let (s, _) = take_n(raw, cur, 1)?;
                Ok([11, ((raw[s] as i8) as i64) as u64, 0])
            }
            12 => {
                let (s, _) = take_n(raw, cur, 1)?;
                Ok([12, u64::from(raw[s]), 0])
            }
            13 => {
                let (s, e) = take_n(raw, cur, 2)?;
                Ok([13, (i16::from_le_bytes(raw[s..e].try_into().unwrap()) as i64) as u64, 0])
            }
            14 => {
                let (s, e) = take_n(raw, cur, 2)?;
                Ok([14, u64::from(u16::from_le_bytes(raw[s..e].try_into().unwrap())), 0])
            }
            15 => {
                let (s, e) = take_n(raw, cur, 4)?;
                Ok([15, (i32::from_le_bytes(raw[s..e].try_into().unwrap()) as i64) as u64, 0])
            }
            16 | 19 => {
                let (s, e) = take_n(raw, cur, 4)?;
                Ok([u64::from(tag), u64::from(u32::from_le_bytes(raw[s..e].try_into().unwrap())), 0])
            }
            17 | 18 => {
                let (s, e) = take_n(raw, cur, 16)?;
                let lo = u64::from_le_bytes(raw[s..s + 8].try_into().unwrap());
                let hi = u64::from_le_bytes(raw[s + 8..e].try_into().unwrap());
                Ok([u64::from(tag), lo, hi])
            }
            20 => {
                let (s, e) = take_n(raw, cur, 4)?;
                let c = char::from_u32(u32::from_le_bytes(raw[s..e].try_into().unwrap()))
                    .ok_or(DecErr::Codec("invalid Unicode scalar in Term char"))?;
                Ok([20, u64::from(c as u32), 0])
            }
            _ => Err(DecErr::Codec("unknown Term tag")),
        }
    }

    let mut cur = 0usize;
    let mut nodes = 0usize;
    match decode_rec(
        ctx,
        &src_bin,
        payload_bytes,
        &mut cur,
        &resolve_atom,
        term_shape_id,
        0,
        &mut nodes,
        max_depth,
        max_nodes,
    ) {
        Ok([t, w0, w1]) => {
            if cur != payload_bytes.len() {
                return Some(write_codec_err(ctx, "trailing Term data"));
            }
            ctx.ret_slots[0] = 0;
            ctx.ret_slots[1] = t;
            ctx.ret_slots[2] = w0;
            ctx.ret_slots[3] = w1;
            ctx.slice_fuel -= 1 + (nodes as i64) + (payload_bytes.len() as i64 >> 6);
            if ctx.slice_fuel <= 0 {
                let st = jit_safepoint(ctx);
                if st != 0 {
                    return Some(Err(st));
                }
            }
            Some(Ok(()))
        }
        Err(DecErr::Memory) => Some(Err(FAULT_MEMORY as u8)),
        Err(DecErr::Codec(msg)) => Some(write_codec_err(ctx, msg)),
    }
}

/// Direct structural `term:eq(a, b)` over `TermArena` / `JitContext` slots (`0` allocations).
pub(in crate::cranelift_jit) fn try_term_eq_arena(
    ctx: &mut JitContext,
    lhs: [u64; 3],
    rhs: [u64; 3],
) -> Option<Result<(), u8>> {
    let max_depth = celc_mir::sum_layout::max_type_depth();
    let max_nodes = celc_mir::value_wire::max_wire_nodes();

    fn eq_rec(
        ctx: &JitContext,
        a: [u64; 3],
        b: [u64; 3],
        depth: usize,
        nodes: &mut usize,
        max_depth: usize,
        max_nodes: usize,
    ) -> Option<bool> {
        if depth > max_depth {
            return None;
        }
        *nodes += 1;
        if *nodes > max_nodes {
            return None;
        }
        if a[0] != b[0] {
            return Some(false);
        }
        match a[0] {
            0 => Some(true),
            1 => Some((a[1] != 0) == (b[1] != 0)),
            2..=5 | 11..=16 | 19 | 20 => Some(a[1] == b[1]),
            17 | 18 => Some(a[1] == b[1] && a[2] == b[2]),
            6 => {
                if a[1] == b[1] {
                    return Some(true);
                }
                Some(text::resolve_str(ctx, a[1])? == text::resolve_str(ctx, b[1])?)
            }
            7 => {
                if a[1] == b[1] {
                    return Some(true);
                }
                Some(binary::binary_slice(ctx, a[1] as usize)? == binary::binary_slice(ctx, b[1] as usize)?)
            }
            8 | 9 => {
                if a[1] == b[1] {
                    return Some(true);
                }
                let (ai, bi) = (a[1] as usize, b[1] as usize);
                let (va, vb) = (ctx.vecs.get(ai)?, ctx.vecs.get(bi)?);
                if va.elem_slots != 1 || vb.elem_slots != 1 {
                    return None;
                }
                let la = ctx.vec_headers.get(ai).map_or(va.len(), |h| h.len as usize);
                let lb = ctx.vec_headers.get(bi).map_or(vb.len(), |h| h.len as usize);
                if la != lb {
                    return Some(false);
                }
                let sa = va.data.as_slice().get(..la)?;
                let sb = vb.data.as_slice().get(..lb)?;
                for (&ca, &cb) in sa.iter().zip(sb.iter()) {
                    if ca == cb {
                        continue;
                    }
                    let (_, cwa) = read_term_node(ctx, ca)?;
                    let (_, cwb) = read_term_node(ctx, cb)?;
                    if !eq_rec(ctx, cwa, cwb, depth + 1, nodes, max_depth, max_nodes)? {
                        return Some(false);
                    }
                }
                Some(true)
            }
            10 => {
                if a[1] == b[1] {
                    return Some(true);
                }
                let (ma, mb) = (ctx.maps.get(a[1] as usize)?, ctx.maps.get(b[1] as usize)?);
                if ma.len() != mb.len() {
                    return Some(false);
                }
                match (ma, mb) {
                    (map::JitMap::Scalar { entries: ea, .. }, map::JitMap::Scalar { entries: eb, .. }) => {
                        for (k, &va) in ea.iter() {
                            let Some(&vb) = eb.get(k) else {
                                return Some(false);
                            };
                            if va == vb {
                                continue;
                            }
                            let (_, cwa) = read_term_node(ctx, va)?;
                            let (_, cwb) = read_term_node(ctx, vb)?;
                            if !eq_rec(ctx, cwa, cwb, depth + 1, nodes, max_depth, max_nodes)? {
                                return Some(false);
                            }
                        }
                        Some(true)
                    }
                    _ => None,
                }
            }
            _ => None,
        }
    }

    super::host_heap::sync_host_cells_len(ctx);
    let mut nodes = 0usize;
    let eq = eq_rec(ctx, lhs, rhs, 0, &mut nodes, max_depth, max_nodes)?;
    ctx.ret_slots[0] = u64::from(eq);
    ctx.slice_fuel -= 1 + (nodes as i64 >> 1);
    if ctx.slice_fuel <= 0 {
        let st = jit_safepoint(ctx);
        if st != 0 {
            return Some(Err(st));
        }
    }
    Some(Ok(()))
}

/// Direct `iolist_size` / `iolist_to_binary` over `TermArena` (`0` `WireToken`s, `0` `Value`s).
pub(in crate::cranelift_jit) fn try_iolist_arena(
    ctx: &mut JitContext,
    root: [u64; 3],
    flatten: bool,
) -> Option<Result<(), u8>> {
    let max_bytes = celc_mir::codecs::max_codec_bytes();
    let max_depth = celc_mir::sum_layout::max_type_depth();
    let max_nodes = celc_mir::value_wire::max_wire_nodes();

    if !matches!(root[0], 7 | 8) {
        return Some(write_codec_err(ctx, "iodata root must be a list or binary"));
    }

    enum IoAbort {
        Fallback,
        Codec(&'static str),
    }

    #[allow(clippy::too_many_arguments)]
    fn walk_io(
        ctx: &JitContext,
        words: [u64; 3],
        depth: usize,
        nodes: &mut usize,
        size: &mut usize,
        out: &mut Vec<u8>,
        flatten: bool,
        max_bytes: usize,
        max_depth: usize,
        max_nodes: usize,
    ) -> Result<(), IoAbort> {
        if depth > max_depth {
            return Err(IoAbort::Codec("Term exceeds maximum nesting depth"));
        }
        *nodes += 1;
        if *nodes > max_nodes {
            return Err(IoAbort::Codec("Term exceeds maximum node budget"));
        }
        let [tag, w0, w1] = words;
        match tag {
            7 => {
                let b = binary::binary_slice(ctx, w0 as usize).ok_or(IoAbort::Fallback)?;
                *size = size.checked_add(b.len()).ok_or(IoAbort::Codec("iodata size overflow"))?;
                if flatten {
                    if *size > max_bytes {
                        return Err(IoAbort::Codec("iodata exceeds byte budget"));
                    }
                    out.extend_from_slice(b);
                }
                Ok(())
            }
            8 => {
                let v_idx = w0 as usize;
                let v = ctx.vecs.get(v_idx).ok_or(IoAbort::Fallback)?;
                if v.elem_slots != 1 {
                    return Err(IoAbort::Fallback);
                }
                let vlen = ctx.vec_headers.get(v_idx).map_or(v.len(), |h| h.len as usize);
                let slice = v.data.as_slice().get(..vlen).ok_or(IoAbort::Fallback)?;
                for &ch in slice {
                    let (_, cw) = read_term_node(ctx, ch).ok_or(IoAbort::Fallback)?;
                    walk_io(ctx, cw, depth + 1, nodes, size, out, flatten, max_bytes, max_depth, max_nodes)?;
                }
                Ok(())
            }
            2 | 11 | 13 | 15 => {
                let byte = u8::try_from(w0 as i64).map_err(|_| IoAbort::Codec("iodata byte outside 0..255"))?;
                *size = size.checked_add(1).ok_or(IoAbort::Codec("iodata size overflow"))?;
                if flatten {
                    if *size > max_bytes {
                        return Err(IoAbort::Codec("iodata exceeds byte budget"));
                    }
                    out.push(byte);
                }
                Ok(())
            }
            3 | 12 | 14 | 16 => {
                let byte = u8::try_from(w0).map_err(|_| IoAbort::Codec("iodata byte outside 0..255"))?;
                *size = size.checked_add(1).ok_or(IoAbort::Codec("iodata size overflow"))?;
                if flatten {
                    if *size > max_bytes {
                        return Err(IoAbort::Codec("iodata exceeds byte budget"));
                    }
                    out.push(byte);
                }
                Ok(())
            }
            17 => {
                let n = ((u128::from(w1) << 64) | u128::from(w0)) as i128;
                let byte = u8::try_from(n).map_err(|_| IoAbort::Codec("iodata byte outside 0..255"))?;
                *size = size.checked_add(1).ok_or(IoAbort::Codec("iodata size overflow"))?;
                if flatten {
                    if *size > max_bytes {
                        return Err(IoAbort::Codec("iodata exceeds byte budget"));
                    }
                    out.push(byte);
                }
                Ok(())
            }
            18 => {
                let n = (u128::from(w1) << 64) | u128::from(w0);
                let byte = u8::try_from(n).map_err(|_| IoAbort::Codec("iodata byte outside 0..255"))?;
                *size = size.checked_add(1).ok_or(IoAbort::Codec("iodata size overflow"))?;
                if flatten {
                    if *size > max_bytes {
                        return Err(IoAbort::Codec("iodata exceeds byte budget"));
                    }
                    out.push(byte);
                }
                Ok(())
            }
            _ => Err(IoAbort::Codec("expected byte, binary or list")),
        }
    }

    super::host_heap::sync_host_cells_len(ctx);
    let mut nodes = 0usize;
    let mut size = 0usize;
    let mut out = if flatten { Vec::with_capacity(64) } else { Vec::new() };
    match walk_io(
        ctx,
        root,
        0,
        &mut nodes,
        &mut size,
        &mut out,
        flatten,
        max_bytes,
        max_depth,
        max_nodes,
    ) {
        Ok(()) => {
            if flatten {
                if !map::check_mem(ctx, out.len()) {
                    return Some(Err(FAULT_MEMORY as u8));
                }
                let Some(bh) = binary::push_buffer(ctx, out) else {
                    return Some(Err(FAULT_MEMORY as u8));
                };
                ctx.ret_slots[0] = 0;
                ctx.ret_slots[1] = bh;
            } else {
                ctx.ret_slots[0] = 0;
                ctx.ret_slots[1] = size as u64;
            }
            ctx.slice_fuel -= 1 + (nodes as i64) + (size as i64 >> 6);
            if ctx.slice_fuel <= 0 {
                let st = jit_safepoint(ctx);
                if st != 0 {
                    return Some(Err(st));
                }
            }
            Some(Ok(()))
        }
        Err(IoAbort::Fallback) => None,
        Err(IoAbort::Codec(msg)) => Some(write_codec_err(ctx, msg)),
    }
}

/// Look up `(Vec<Heap<Term>> shape, Map<atom, Heap<Term>> shape)` for a `Term` shape id in `host_heap::Operations`.
pub(in crate::cranelift_jit) fn term_container_shapes(
    ops: &super::host_heap::Operations,
    shape_id: u32,
) -> Option<(&ValueShape, &ValueShape)> {
    let shape = ops.get_shape(shape_id as usize)?;
    let ValueShape::Enum { variants, .. } = shape else {
        return None;
    };
    let vec_shape = variants.get(8)?.1.as_ref()?;
    let map_shape = variants.get(10)?.1.as_ref()?;
    Some((vec_shape, map_shape))
}
