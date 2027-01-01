//! Heap intrinsics for compiled entry points whose ABI carries VM heap values.
//! Slots in generated code index a flat parallel table (`host_inline_data` +
//! `host_inline_meta`) for fast Cranelift IR inline pack/unpack, falling back
//! to `host_vm_cells` for general VM values and lazy export.
use super::{
    FAULT_CODEC, FAULT_INVALID_VALUE, FAULT_MEMORY, JitContext, ShapeLayout, Value, ValueShape,
    codecs, decode_entry_value, encode_entry_value, is_heap_carrier, jit_safepoint, map,
};
use crate::eval::{logical_value_bytes, typed_logical_bytes};
use indexmap::IndexMap;
use std::sync::Arc;
use celc_mir::heap_codec::{self, Prepared};

pub(super) const FAST_MAX_WORDS: usize = 3;
/// Low-32-bit sentinel for invocation-local flat scalar `Term` (`[tag, w0, w1]`).
/// Bit 0 is `0` (so Cranelift's inline `expected_meta_low` check always routes to `unpack`),
/// and `!= 0` (so it never collides with `host_vm_cells` `meta == 0`).
/// Upper 32 bits store `shape_id` in `ops.shapes` for lazy `export()`.
pub(in crate::cranelift_jit) const META_LOCAL_TERM_LOW: u64 = 2;

#[inline]
pub(in crate::cranelift_jit) fn is_local_term_meta(meta: u64) -> bool {
    (meta & 0xFFFF_FFFF) == META_LOCAL_TERM_LOW
}

pub(in crate::cranelift_jit) fn is_std_term_shape(shape: &ValueShape) -> bool {
    let ValueShape::Enum { variants, .. } = shape else {
        return false;
    };
    variants.len() == 21
        && variants[0].0 == "Nil"
        && variants[6].0 == "Str"
        && variants[7].0 == "Bin"
        && variants[8].0 == "List"
        && variants[9].0 == "Tuple"
        && variants[17].0 == "I128"
        && variants[20].0 == "Char"
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(in crate::cranelift_jit) struct FastHostCell {
    pub meta: u64,
    pub words: [u64; FAST_MAX_WORDS],
}

pub(super) struct HostHeapOp {
    prepared: Arc<Prepared>,
    op_code: u8,
    owned: bool,
    compact_tag: bool,
    is_std_term: bool,
    shape_id: u32,
    fast_len: u8,
    clone_plan: Option<Arc<super::ClonePlan>>,
}

#[derive(Default)]
pub(super) struct Operations {
    entries: IndexMap<String, HostHeapOp>,
    shapes: Vec<ValueShape>,
    term_packs: Vec<Option<Arc<Prepared>>>,
}

impl Operations {
    #[inline]
    pub(in crate::cranelift_jit) fn get_shape(&self, shape_id: usize) -> Option<&ValueShape> {
        self.shapes.get(shape_id)
    }
}

fn shape_is_fast_carrier_only(shape: &ValueShape) -> bool {
    match shape {
        ValueShape::Bool
        | ValueShape::Char
        | ValueShape::U64
        | ValueShape::I64
        | ValueShape::Narrow(_)
        | ValueShape::Float(_)
        | ValueShape::Atom => true,
        ValueShape::Struct { .. } if is_heap_carrier(shape) => true,
        ValueShape::Struct { fields, .. } => {
            fields.iter().all(|(_, f)| shape_is_fast_carrier_only(f))
        }
        ValueShape::Option(inner) => shape_is_fast_carrier_only(inner),
        ValueShape::Result(ok, err) => {
            shape_is_fast_carrier_only(ok) && shape_is_fast_carrier_only(err)
        }
        ValueShape::Enum { variants, .. } => {
            !super::has_indirect_enum_variant(shape)
                && variants
                    .iter()
                    .all(|(_, p)| p.as_ref().is_none_or(shape_is_fast_carrier_only))
        }
        _ => false,
    }
}

pub(super) fn is_compact_tag_shape(shape: &ValueShape) -> bool {
    let Some(layout) = ShapeLayout::of(shape) else {
        return false;
    };
    if layout.slots.len() != FAST_MAX_WORDS + 1 {
        return false;
    }
    match shape {
        ValueShape::Enum { variants, .. } => variants.len() <= 255,
        ValueShape::Option(_) => !super::is_niche_option(shape),
        ValueShape::Result(_, _) => true,
        _ => false,
    }
}

fn fast_slot_info(
    shape: &ValueShape,
    owned: bool,
    is_std_term: bool,
) -> (u8, bool, Option<Arc<super::ClonePlan>>) {
    if is_std_term || super::has_indirect_enum_variant(shape) {
        return (0, false, None);
    }
    let Some(layout) = ShapeLayout::of(shape) else {
        return (0, false, None);
    };
    let n = layout.slots.len();
    let (fast_len, compact_tag) = if (1..=FAST_MAX_WORDS).contains(&n) {
        (n as u8, false)
    } else if n == FAST_MAX_WORDS + 1 && is_compact_tag_shape(shape) {
        (n as u8, true)
    } else {
        return (0, false, None);
    };
    if shape_is_fast_carrier_only(shape) {
        return (fast_len, compact_tag, None);
    }
    if !owned {
        if let Some(plan) = super::ClonePlan::new(shape) {
            return (fast_len, compact_tag, Some(Arc::new(plan)));
        }
    }
    (0, false, None)
}

#[inline]
pub(super) fn expected_meta_low(shape_id: u32, owned: bool, compact_tag: bool) -> u64 {
    (u64::from(shape_id) << 3) | (u64::from(owned) << 2) | (u64::from(compact_tag) << 1) | 1
}

#[inline]
pub(super) fn encode_meta(op_id: u32, shape_id: u32, owned: bool, compact_tag: bool, tag_byte: u8) -> u64 {
    (u64::from(op_id) << 32)
        | (u64::from(tag_byte) << 24)
        | expected_meta_low(shape_id, owned, compact_tag)
}

pub(super) fn intern_shape_id(ops: &mut Operations, shape: &ValueShape) -> u32 {
    if let Some(pos) = ops.shapes.iter().position(|s| s == shape) {
        pos as u32
    } else {
        let id = ops.shapes.len() as u32;
        let lazy_pack = is_std_term_shape(shape).then(|| {
            heap_codec::name(shape, false)
                .ok()
                .and_then(|n| heap_codec::prepared(&n).ok())
        }).flatten();
        ops.shapes.push(shape.clone());
        ops.term_packs.push(lazy_pack);
        id
    }
}

pub(super) fn intern_fast_pack(ops: &mut Operations, name: &str) -> Option<(u32, u32, u8, bool)> {
    let op_id = intern(ops, name).ok()?;
    let entry = ops.entries.get_index(op_id as usize)?.1;
    if entry.fast_len > 0 && entry.clone_plan.is_none() && !entry.owned && entry.op_code == 0 {
        Some((op_id, entry.shape_id, entry.fast_len, entry.compact_tag))
    } else {
        None
    }
}

pub(super) fn intern_fast_unpack_any(
    ops: &mut Operations,
    name: &str,
) -> Option<(u32, u32, u8, bool, bool)> {
    let op_id = intern(ops, name).ok()?;
    let entry = ops.entries.get_index(op_id as usize)?.1;
    if entry.fast_len > 0 && !entry.owned && entry.op_code == 1 {
        Some((
            op_id,
            entry.shape_id,
            entry.fast_len,
            entry.compact_tag,
            entry.clone_plan.is_some(),
        ))
    } else {
        None
    }
}

pub(super) fn intern_std_term_op(
    ops: &mut Operations,
    name: &str,
) -> Option<(u32, u32, bool)> {
    let op_id = intern(ops, name).ok()?;
    let entry = ops.entries.get_index(op_id as usize)?.1;
    if !entry.owned && entry.is_std_term && matches!(entry.op_code, 0 | 1) {
        Some((op_id, entry.shape_id, entry.op_code == 0))
    } else {
        None
    }
}

pub(super) fn intern(ops: &mut Operations, name: &str) -> Result<u32, String> {
    let index = match ops.entries.get_index_of(name) {
        Some(index) => index,
        None => {
            let prepared = heap_codec::prepared(name)?;
            let op_code = prepared.operation_code();
            let owned = matches!(op_code, 3 | 4);
            let shape = prepared.shape();
            let shape_id = intern_shape_id(ops, shape);
            let is_std_term = is_std_term_shape(shape);
            let (fast_len, compact_tag, clone_plan) = fast_slot_info(shape, owned, is_std_term);
            ops.entries
                .insert_full(
                    name.to_owned(),
                    HostHeapOp {
                        prepared,
                        op_code,
                        owned,
                        compact_tag,
                        is_std_term,
                        shape_id,
                        fast_len,
                        clone_plan,
                    },
                )
                .0
        }
    };
    u32::try_from(index).map_err(|_| "too many host heap operations".into())
}

#[inline]
pub(super) fn fast_cell_shape(
    ops: &Operations,
    meta: u64,
) -> Option<(&ValueShape, usize, bool)> {
    if meta == 0 || is_local_term_meta(meta) {
        return None;
    }
    let op_id = (meta >> 32) as u32;
    if op_id == u32::MAX {
        return None;
    }
    let entry = ops.entries.get_index(op_id as usize)?.1;
    (entry.fast_len > 0).then(|| {
        (
            entry.prepared.shape(),
            entry.fast_len as usize,
            entry.compact_tag,
        )
    })
}

#[inline]
pub(super) fn sync_host_cells_len(ctx: &mut JitContext) {
    sync_len(ctx);
}

#[inline]
fn sync_len(ctx: &mut JitContext) {
    let len = ctx.host_cells_len;
    if ctx.host_cells.len() < len {
        unsafe {
            ctx.host_cells.set_len(len);
        }
    }
}

#[inline]
fn store_raw(ctx: &mut JitContext, words: [u64; FAST_MAX_WORDS], meta: u64, vm_val: Option<Value>) -> u64 {
    sync_len(ctx);
    let id = ctx.host_cells.len();
    if id == ctx.host_cells.capacity() {
        let extra = if id == 0 { 2 } else { id };
        ctx.host_cells.reserve(extra);
    }
    ctx.host_cells.push(FastHostCell { meta, words });
    if let Some(v) = vm_val {
        ctx.host_vm_cells.insert(id, v);
    }
    ctx.host_cells_ptr = ctx.host_cells.as_mut_ptr();
    ctx.host_cells_len = id + 1;
    ctx.host_cells_cap = ctx.host_cells.capacity();
    id as u64
}

pub(super) fn import(ctx: &mut JitContext, value: &Value) -> Option<u64> {
    let size = logical_value_bytes(value).ok()?;
    if !map::check_mem(ctx, size) {
        return None;
    }
    let retained = match value {
        Value::U64(raw) => heap_codec::OwnedHandle::try_retain(*raw)
            .map(Value::Owned)
            .unwrap_or(Value::U64(*raw)),
        other => other.clone(),
    };
    Some(store_raw(ctx, [0; FAST_MAX_WORDS], 0, Some(retained)))
}

#[inline]
#[allow(dead_code)]
pub(super) fn store_local_term(ctx: &mut JitContext, shape_id: u32, words: [u64; FAST_MAX_WORDS]) -> u64 {
    let meta = (u64::from(shape_id) << 32) | META_LOCAL_TERM_LOW;
    store_raw(ctx, words, meta, None)
}

#[inline]
#[allow(dead_code)]
pub(super) fn reserve_local_terms(ctx: &mut JitContext, additional: usize) {
    sync_len(ctx);
    ctx.host_cells.reserve(additional);
    ctx.host_cells_ptr = ctx.host_cells.as_mut_ptr();
    ctx.host_cells_cap = ctx.host_cells.capacity();
}

#[inline]
#[allow(dead_code)]
pub(super) fn push_local_term_reserved(ctx: &mut JitContext, meta: u64, words: [u64; FAST_MAX_WORDS]) -> u64 {
    let id = ctx.host_cells.len();
    ctx.host_cells.push(FastHostCell { meta, words });
    ctx.host_cells_len = id + 1;
    id as u64
}

#[inline]
#[allow(dead_code)]
pub(super) fn finish_local_terms_batch(ctx: &mut JitContext) {
    ctx.host_cells_ptr = ctx.host_cells.as_mut_ptr();
    ctx.host_cells_len = ctx.host_cells.len();
    ctx.host_cells_cap = ctx.host_cells.capacity();
}

pub(super) fn read_local_term(ctx: &JitContext, slot: u64) -> Option<[u64; FAST_MAX_WORDS]> {
    let idx = slot as usize;
    if idx >= ctx.host_cells_len {
        return None;
    }
    let cell = unsafe { *ctx.host_cells_ptr.add(idx) };
    is_local_term_meta(cell.meta).then_some(cell.words)
}

pub(super) fn cell_bytes(ctx: &JitContext, slot: u64) -> Option<usize> {
    if super::term_arena::is_term_arena_handle(slot) {
        return super::term_arena::term_node_bytes(ctx, slot, 0);
    }
    let idx = slot as usize;
    if idx >= ctx.host_cells_len {
        return None;
    }
    let meta = unsafe { (*ctx.host_cells_ptr.add(idx)).meta };
    if is_local_term_meta(meta) {
        let words = unsafe { (*ctx.host_cells_ptr.add(idx)).words };
        let extra = match words[0] {
            6 => super::text::resolve_len_and_cap(ctx, words[1])?.1,
            7 => super::binary::binary_slice(ctx, words[1] as usize)?.len(),
            _ => 0,
        };
        return Some(32usize.saturating_add(extra));
    }
    if meta == 0 {
        let v = ctx.host_vm_cells.get(&idx)?;
        return logical_value_bytes(v).ok();
    }
    let op_id = (meta >> 32) as u32;
    if op_id == u32::MAX {
        let v = ctx.host_vm_cells.get(&idx)?;
        return logical_value_bytes(v).ok();
    }
    let ops = unsafe { &*ctx.host_heap_ops };
    let entry = ops.entries.get_index(op_id as usize)?.1;
    if entry.clone_plan.is_some() && entry.fast_len > 0 {
        let cell = unsafe { *ctx.host_cells_ptr.add(idx) };
        let mut unpacked = [0u64; FAST_MAX_WORDS + 1];
        let len = entry.fast_len as usize;
        if entry.compact_tag {
            unpacked[0] = (cell.meta >> 24) & 0xFF;
            unpacked[1..1 + FAST_MAX_WORDS].copy_from_slice(&cell.words);
        } else {
            unpacked[..len].copy_from_slice(&cell.words[..len]);
        }
        return codecs::measure(ctx, entry.prepared.shape(), &unpacked[..len])
            .map(|(b, _)| b.saturating_add(16));
    }
    Some(entry.fast_len as usize * 8 + 16)
}

pub(super) fn export(ctx: &JitContext, slot: u64) -> Option<Value> {
    if super::term_arena::is_term_arena_handle(slot) {
        let (shape_id_u32, words) = super::term_arena::read_term_node(ctx, slot)?;
        let shape_id = shape_id_u32 as usize;
        let ops = unsafe { &*ctx.host_heap_ops };
        let term_shape = ops.shapes.get(shape_id)?;
        let (decoded, _) = decode_entry_value(ctx, term_shape, &words)?;
        let prepared = match ops.term_packs.get(shape_id).and_then(|p| p.as_ref()) {
            Some(p) => Arc::clone(p),
            None => {
                let pack_name = heap_codec::name(term_shape, false).ok()?;
                heap_codec::prepared(&pack_name).ok()?
            }
        };
        return match prepared.execute_lazy(&[&decoded]).ok()? {
            Value::Ok(field) => Some(*field),
            _ => None,
        };
    }
    let idx = slot as usize;
    if idx >= ctx.host_cells_len {
        return None;
    }
    let meta = unsafe { (*ctx.host_cells_ptr.add(idx)).meta };
    if is_local_term_meta(meta) {
        let shape_id = (meta >> 32) as usize;
        let ops = unsafe { &*ctx.host_heap_ops };
        let term_shape = ops.shapes.get(shape_id)?;
        let words = unsafe { (*ctx.host_cells_ptr.add(idx)).words };
        let (decoded, _) = decode_entry_value(ctx, term_shape, &words)?;
        let prepared = match ops.term_packs.get(shape_id).and_then(|p| p.as_ref()) {
            Some(p) => Arc::clone(p),
            None => {
                let pack_name = heap_codec::name(term_shape, false).ok()?;
                heap_codec::prepared(&pack_name).ok()?
            }
        };
        return match prepared.execute_lazy(&[&decoded]).ok()? {
            Value::Ok(field) => Some(*field),
            _ => None,
        };
    }
    if meta == 0 {
        return ctx.host_vm_cells.get(&idx).cloned();
    }
    let op_id = (meta >> 32) as u32;
    if op_id == u32::MAX {
        return ctx.host_vm_cells.get(&idx).cloned();
    }
    let ops = unsafe { &*ctx.host_heap_ops };
    let entry = ops.entries.get_index(op_id as usize)?.1;
    let cell = unsafe { *ctx.host_cells_ptr.add(idx) };
    let mut unpacked = [0u64; FAST_MAX_WORDS + 1];
    let len = entry.fast_len as usize;
    if entry.compact_tag {
        unpacked[0] = (cell.meta >> 24) & 0xFF;
        unpacked[1..1 + FAST_MAX_WORDS].copy_from_slice(&cell.words);
    } else {
        unpacked[..len].copy_from_slice(&cell.words[..len]);
    }
    let (decoded, _) = decode_entry_value(ctx, entry.prepared.shape(), &unpacked[..len])?;
    match entry.prepared.execute_lazy(&[&decoded]).ok()? {
        Value::Ok(field) => Some(*field),
        _ => None,
    }
}

fn preflight(ctx: &mut JitContext, scratch: usize, work: u64) -> Result<(), u32> {
    let peak = ctx.heap_bytes.checked_add(scratch).ok_or(FAULT_MEMORY)?;
    if peak > ctx.max_memory_bytes {
        return Err(FAULT_MEMORY);
    }
    ctx.peak_heap_bytes = ctx.peak_heap_bytes.max(peak);
    ctx.slice_fuel = ctx
        .slice_fuel
        .saturating_sub(i64::try_from(work).unwrap_or(i64::MAX));
    if ctx.slice_fuel <= 0 {
        let fault = jit_safepoint(ctx);
        if fault != 0 {
            return Err(u32::from(fault));
        }
    }
    Ok(())
}

pub(super) fn check_result(ctx: &mut JitContext, shape: &ValueShape) -> Result<(), u32> {
    sync_len(ctx);
    let (bytes, work) = codecs::measure(ctx, shape, &ctx.ret_slots).ok_or(FAULT_INVALID_VALUE)?;
    preflight(ctx, bytes, work)
}

fn write_payload(
    ctx: &mut JitContext,
    tag: u64,
    shape: &ValueShape,
    value: &Value,
) -> Result<(), u32> {
    let bytes = typed_logical_bytes(value, shape).map_err(|_| FAULT_MEMORY)?;
    preflight(ctx, bytes, 1 + bytes as u64 / 8)?;
    let mut result = Vec::with_capacity(8);
    result.push(tag);
    let encoded = encode_entry_value(ctx, shape, value, &mut result);
    if ctx.fault == FAULT_MEMORY || ctx.heap_bytes > ctx.max_memory_bytes {
        return Err(FAULT_MEMORY);
    }
    encoded.ok_or(FAULT_INVALID_VALUE)?;
    ctx.ret_slots
        .get_mut(..result.len())
        .ok_or(FAULT_INVALID_VALUE)?
        .copy_from_slice(&result);
    if result.len() < ctx.ret_slots.len() {
        ctx.ret_slots[result.len()..].fill(0);
    }
    Ok(())
}

#[inline]
fn prepare_std_term_owned_word(ctx: &mut JitContext, tag: u64, w0: &mut u64) -> Result<(), u32> {
    match tag {
        6 => {
            if (*w0 & super::text::BORROWED_TEXT_TAG) != 0 {
                *w0 = super::text::jit_text_clone(ctx as *mut JitContext, *w0);
                if ctx.fault != super::FAULT_NONE {
                    return Err(ctx.fault);
                }
            } else {
                if ctx.text_fast_handle == *w0 {
                    ctx.sync_text_fast();
                    ctx.text_fast_cap = 0;
                }
                if (*w0 & super::text::CONST_TEXT_TAG) == 0 && (*w0 as usize) >= ctx.texts.len() {
                    return Err(FAULT_INVALID_VALUE);
                }
            }
        }
        7 => {
            let idx = *w0 as usize;
            if idx >= ctx.binaries.len() {
                return Err(FAULT_INVALID_VALUE);
            }
            super::binary::invalidate_binary_cap(ctx, idx);
        }
        8 | 9 => {
            let idx = *w0 as usize;
            if idx >= ctx.vecs.len() {
                return Err(FAULT_INVALID_VALUE);
            }
            super::vec::sync_vec_len(ctx, idx);
            if let Some(hdr) = ctx.vec_headers.get_mut(idx) {
                hdr.fast_cap = 0;
            }
        }
        10 => {
            let idx = *w0 as usize;
            if idx >= ctx.maps.len() {
                return Err(FAULT_INVALID_VALUE);
            }
            if let Some(hdr) = ctx.map_scalar_headers.get_mut(idx) {
                hdr.writable_cap = 0;
            }
        }
        _ => {}
    }
    Ok(())
}

fn pack(ctx: &mut JitContext, id: u32, entry: &HostHeapOp) -> Result<(), u32> {
    if entry.fast_len > 0 {
        let len = entry.fast_len as usize;
        let bytes = len * 8 + 16;
        if !map::check_mem(ctx, bytes) {
            return Err(FAULT_MEMORY);
        }
        let mut unpacked = [0u64; FAST_MAX_WORDS + 1];
        unpacked[..len].copy_from_slice(&ctx.arg_slots[..len]);
        if let Some(plan) = &entry.clone_plan {
            if !super::prepare_owned_slots_for_pack(ctx, plan, &mut unpacked[..len]) {
                return Err(if ctx.fault != super::FAULT_NONE {
                    ctx.fault
                } else {
                    FAULT_INVALID_VALUE
                });
            }
        }
        ctx.slice_fuel -= 1;
        if ctx.slice_fuel <= 0 {
            let fault = jit_safepoint(ctx);
            if fault != 0 {
                return Err(u32::from(fault));
            }
        }
        let mut words = [0u64; FAST_MAX_WORDS];
        let tag_byte = if entry.compact_tag {
            words.copy_from_slice(&unpacked[1..1 + FAST_MAX_WORDS]);
            unpacked[0] as u8
        } else {
            words[..len].copy_from_slice(&unpacked[..len]);
            0
        };
        let meta = encode_meta(id, entry.shape_id, entry.owned, entry.compact_tag, tag_byte);
        let cell_id = store_raw(ctx, words, meta, None);
        ctx.ret_slots[0] = 0;
        ctx.ret_slots[1] = cell_id;
        return Ok(());
    }
    celc_mir::perf_telemetry::record_cell_alloc_owned("cell_alloc_owned");
    if !entry.owned && entry.op_code == 0 && entry.is_std_term {
        let tag = ctx.arg_slots[0];
        if tag <= 20 {
            let mut w0 = ctx.arg_slots[1];
            let w1 = ctx.arg_slots[2];
            if !map::check_mem(ctx, 32) {
                return Err(FAULT_MEMORY);
            }
            prepare_std_term_owned_word(ctx, tag, &mut w0)?;
            ctx.slice_fuel -= 1;
            if ctx.slice_fuel <= 0 {
                let fault = jit_safepoint(ctx);
                if fault != 0 {
                    return Err(u32::from(fault));
                }
            }
            let handle = super::term_arena::push_term_node(ctx, entry.shape_id, [tag, w0, w1])
                .ok_or(FAULT_MEMORY)?;
            ctx.ret_slots[0] = 0;
            ctx.ret_slots[1] = handle;
            return Ok(());
        }
    }
    sync_len(ctx);
    super::binary::sync_all_binary_lens(ctx);
    let op = &entry.prepared;
    let shape = op.shape();
    let (bytes, work) = codecs::measure(ctx, shape, &ctx.arg_slots).ok_or(FAULT_INVALID_VALUE)?;
    preflight(ctx, bytes.saturating_mul(2), work)?;
    let decoded = decode_entry_value(ctx, shape, &ctx.arg_slots);
    super::binary::refresh_shared_write_caps(ctx);
    let (value, _) = decoded.ok_or(FAULT_INVALID_VALUE)?;
    let result = op.execute_lazy(&[&value]).map_err(|msg| {
        ctx.codec_error = Some(msg);
        FAULT_CODEC
    })?;
    match result {
        Value::Ok(field) => {
            let field_bytes = logical_value_bytes(&field).map_err(|_| FAULT_MEMORY)?;
            if !map::check_mem(ctx, bytes.saturating_add(field_bytes)) {
                return Err(FAULT_MEMORY);
            }
            let cell_id = store_raw(ctx, [0; FAST_MAX_WORDS], 0, Some(*field));
            ctx.ret_slots[0] = 0;
            ctx.ret_slots[1] = cell_id;
            Ok(())
        }
        Value::Err(error) => write_payload(ctx, 1, &ValueShape::HeapText, &error),
        _ => Err(FAULT_INVALID_VALUE),
    }
}

fn unpack(ctx: &mut JitContext, entry: &HostHeapOp) -> Result<(), u32> {
    let raw_slot = ctx.arg_slots[0];
    if !entry.owned && super::term_arena::is_term_arena_handle(raw_slot) {
        let (shape_id, [tag, mut w0, w1]) =
            super::term_arena::read_term_node(ctx, raw_slot).ok_or(FAULT_INVALID_VALUE)?;
        if shape_id != entry.shape_id || ctx.ret_slots.len() < 4 {
            return Err(FAULT_INVALID_VALUE);
        }
        match tag {
            6 => {
                w0 = super::text::jit_text_clone(ctx as *mut JitContext, w0);
                if ctx.fault != super::FAULT_NONE {
                    return Err(ctx.fault);
                }
            }
            7 => {
                w0 = super::binary::jit_binary_clone(ctx as *mut JitContext, w0);
                if ctx.fault != super::FAULT_NONE {
                    return Err(ctx.fault);
                }
            }
            8 | 9 => {
                w0 = super::vec::jit_vec_clone(ctx as *mut JitContext, w0);
                if ctx.fault != super::FAULT_NONE {
                    return Err(ctx.fault);
                }
            }
            10 => {
                w0 = super::map::jit_map_clone(ctx as *mut JitContext, w0);
                if ctx.fault != super::FAULT_NONE {
                    return Err(ctx.fault);
                }
            }
            _ => {}
        }
        ctx.slice_fuel -= 1;
        if ctx.slice_fuel <= 0 {
            let fault = jit_safepoint(ctx);
            if fault != 0 {
                return Err(u32::from(fault));
            }
        }
        ctx.ret_slots[0] = 0;
        ctx.ret_slots[1] = tag;
        ctx.ret_slots[2] = w0;
        ctx.ret_slots[3] = w1;
        return Ok(());
    }
    sync_len(ctx);
    let slot = raw_slot as usize;
    if slot >= ctx.host_cells_len {
        return Err(FAULT_INVALID_VALUE);
    }
    let meta = ctx.host_cells[slot].meta;
    if !entry.owned && is_local_term_meta(meta) && ((meta >> 32) as u32 == entry.shape_id) {
        let [tag, mut w0, w1] = ctx.host_cells[slot].words;
        if ctx.ret_slots.len() < 4 {
            return Err(FAULT_INVALID_VALUE);
        }
        match tag {
            6 => {
                let s = super::text::resolve_str(ctx, w0).ok_or(FAULT_INVALID_VALUE)?.to_owned();
                if !map::check_mem(ctx, s.capacity()) {
                    return Err(FAULT_MEMORY);
                }
                w0 = ctx.texts.len() as u64;
                ctx.texts.push(s);
            }
            7 => {
                super::binary::sync_binary_len(ctx, w0 as usize);
                let b = ctx.binaries.get(w0 as usize).ok_or(FAULT_INVALID_VALUE)?.clone();
                if !map::check_mem(ctx, std::mem::size_of::<super::vec::VecHeader<u8>>()) {
                    return Err(FAULT_MEMORY);
                }
                w0 = super::binary::push_view(ctx, b).ok_or(FAULT_MEMORY)?;
            }
            _ => {}
        }
        ctx.slice_fuel -= 1;
        if ctx.slice_fuel <= 0 {
            let fault = jit_safepoint(ctx);
            if fault != 0 {
                return Err(u32::from(fault));
            }
        }
        ctx.ret_slots[0] = 0;
        ctx.ret_slots[1] = tag;
        ctx.ret_slots[2] = w0;
        ctx.ret_slots[3] = w1;
        return Ok(());
    }
    let low_mask = if entry.compact_tag { 0x00FF_FFFF } else { 0xFFFF_FFFF };
    if meta != 0 && (meta & low_mask) == expected_meta_low(entry.shape_id, entry.owned, entry.compact_tag) {
        let len = entry.fast_len as usize;
        let words = ctx.host_cells[slot].words;
        let needed = if entry.compact_tag { 2 + FAST_MAX_WORDS } else { 1 + len };
        if ctx.ret_slots.len() < needed {
            return Err(FAULT_INVALID_VALUE);
        }
        let mut unpacked = [0u64; FAST_MAX_WORDS + 1];
        if entry.compact_tag {
            unpacked[0] = (meta >> 24) & 0xFF;
            unpacked[1..1 + FAST_MAX_WORDS].copy_from_slice(&words);
        } else {
            unpacked[..len].copy_from_slice(&words[..len]);
        }
        if let Some(plan) = &entry.clone_plan {
            if !super::deep_clone_slots(ctx, plan, &mut unpacked[..len]) {
                return Err(if ctx.fault != super::FAULT_NONE {
                    ctx.fault
                } else {
                    FAULT_MEMORY
                });
            }
        }
        ctx.slice_fuel -= 1;
        if ctx.slice_fuel <= 0 {
            let fault = jit_safepoint(ctx);
            if fault != 0 {
                return Err(u32::from(fault));
            }
        }
        ctx.ret_slots[0] = 0;
        ctx.ret_slots[1..1 + len].copy_from_slice(&unpacked[..len]);
        return Ok(());
    }
    if meta == 0 {
        if let Some(Value::Bytes(bytes)) = ctx.host_vm_cells.get(&slot) {
            let len = bytes.len();
            preflight(ctx, len, len as u64)?;
            let op = &entry.prepared;
            let field = ctx.host_vm_cells.get(&slot).ok_or(FAULT_INVALID_VALUE)?;
            let result = op.execute(&[field]).map_err(|msg| {
                ctx.codec_error = Some(msg);
                FAULT_CODEC
            })?;
            return match result {
                Value::Ok(payload) => write_payload(ctx, 0, op.shape(), &payload),
                Value::Err(error) => write_payload(ctx, 1, &ValueShape::HeapText, &error),
                _ => Err(FAULT_INVALID_VALUE),
            };
        }
    }

    let handle = export(ctx, slot as u64).ok_or(FAULT_INVALID_VALUE)?;
    let op = &entry.prepared;
    let res = match op.with_local_payload(&handle, |payload| {
        write_payload(ctx, 0, op.shape(), payload)
    }) {
        Ok(result) => result,
        Err(msg) => return write_payload(ctx, 1, &ValueShape::HeapText, &Value::Text(msg)),
    };
    if res.is_ok() && entry.fast_len > 0 && meta == 0 {
        let len = entry.fast_len as usize;
        let mut unpacked = [0u64; FAST_MAX_WORDS + 1];
        unpacked[..len].copy_from_slice(&ctx.ret_slots[1..1 + len]);
        let can_cache = match &entry.clone_plan {
            Some(plan) => {
                if super::deep_clone_slots(ctx, plan, &mut unpacked[..len]) {
                    true
                } else {
                    ctx.fault = super::FAULT_NONE;
                    false
                }
            }
            None => true,
        };
        if can_cache {
            let mut words = [0u64; FAST_MAX_WORDS];
            let tag_byte = if entry.compact_tag {
                words.copy_from_slice(&unpacked[1..1 + FAST_MAX_WORDS]);
                unpacked[0] as u8
            } else {
                words[..len].copy_from_slice(&unpacked[..len]);
                0
            };
            ctx.host_cells[slot] = FastHostCell {
                meta: encode_meta(u32::MAX, entry.shape_id, entry.owned, entry.compact_tag, tag_byte),
                words,
            };
        }
    }
    res
}

pub(super) extern "C" fn jit_term_box_fast(
    raw: *mut JitContext,
    shape_id: u32,
    tag: u64,
    mut w0: u64,
    w1: u64,
) -> u64 {
    let ctx = unsafe { &mut *raw };
    if tag > 20 {
        ctx.fault = FAULT_INVALID_VALUE;
        return u64::MAX;
    }
    if !map::check_mem(ctx, 32) {
        return u64::MAX;
    }
    if let Err(f) = prepare_std_term_owned_word(ctx, tag, &mut w0) {
        ctx.fault = f;
        return u64::MAX;
    }
    match super::term_arena::push_term_node(ctx, shape_id, [tag, w0, w1]) {
        Some(h) => h,
        None => {
            ctx.fault = FAULT_MEMORY;
            u64::MAX
        }
    }
}

pub(super) extern "C" fn jit_term_unbox_fast(
    raw: *mut JitContext,
    op_id: u32,
    raw_slot: u64,
    elide_clone: u8,
) -> u8 {
    let ctx = unsafe { &mut *raw };
    let ops = unsafe { &*ctx.host_heap_ops };
    let Some((_, entry)) = ops.entries.get_index(op_id as usize) else {
        return FAULT_INVALID_VALUE as u8;
    };
    if super::term_arena::is_term_arena_handle(raw_slot) {
        let Some((shape_id, [tag, mut w0, w1])) = super::term_arena::read_term_node(ctx, raw_slot) else {
            return FAULT_INVALID_VALUE as u8;
        };
        if shape_id != entry.shape_id {
            return FAULT_INVALID_VALUE as u8;
        }
        if elide_clone == 0 {
            match tag {
                6 => {
                    w0 = super::text::jit_text_clone(ctx as *mut JitContext, w0);
                    if ctx.fault != super::FAULT_NONE {
                        return ctx.fault as u8;
                    }
                }
                7 => {
                    w0 = super::binary::jit_binary_clone(ctx as *mut JitContext, w0);
                    if ctx.fault != super::FAULT_NONE {
                        return ctx.fault as u8;
                    }
                }
                8 | 9 => {
                    w0 = super::vec::jit_vec_clone(ctx as *mut JitContext, w0);
                    if ctx.fault != super::FAULT_NONE {
                        return ctx.fault as u8;
                    }
                }
                10 => {
                    w0 = super::map::jit_map_clone(ctx as *mut JitContext, w0);
                    if ctx.fault != super::FAULT_NONE {
                        return ctx.fault as u8;
                    }
                }
                _ => {}
            }
        }
        ctx.ret_slots[0] = 0;
        ctx.ret_slots[1] = tag;
        ctx.ret_slots[2] = w0;
        ctx.ret_slots[3] = w1;
        return 0;
    }
    ctx.arg_slots[0] = raw_slot;
    match unpack(ctx, entry) {
        Ok(()) => 0,
        Err(f) => f as u8,
    }
}

pub(super) extern "C" fn jit_host_heap(raw: *mut JitContext, id: u32) -> u8 {
    let ctx = unsafe { &mut *raw };
    // CompiledProgram owns this immutable table for the entire trampoline call.
    let ops = unsafe { &*ctx.host_heap_ops };
    let Some((_, entry)) = ops.entries.get_index(id as usize) else {
        return FAULT_INVALID_VALUE as u8;
    };
    let result = match entry.op_code {
        0 | 3 => pack(ctx, id, entry),
        1 | 4 => unpack(ctx, entry),
        _ => Err(FAULT_INVALID_VALUE),
    };
    result.err().unwrap_or(0) as u8
}
