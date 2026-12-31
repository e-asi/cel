//! Instruction-level Cranelift IR lowering for pure scalar/struct/sum MIR ops.

use cranelift_codegen::ir::condcodes::{FloatCC, IntCC};
use cranelift_codegen::ir::{types, Block, FuncRef, InstBuilder, InstructionData, MemFlags, Opcode, StackSlotData, StackSlotKind, Value as ClifVal, ValueDef};
use cranelift_frontend::FunctionBuilder;
use celc_mir::nested::{Binary, Function, Op, Reg, TextQuery, Unary};
use celc_mir::sum_layout::{FloatKind, Value, ValueShape};
use celc_parser::bitwise::Bitwise;
use celc_parser::narrow::NarrowInt;
use celc_parser::wide::WideInt;

use super::lower::{load_slot, store_slot, store_slots, RuntimeHelperRefs};
use super::map::CONST_MAP_KEY_BIT;
use super::text::{BORROWED_TEXT_TAG, CONST_TEXT_TAG};
use super::{
    encode_value, shape_is_signed_int, intern_clone_shape, needs_deep_clone, ShapeLayout, FAULT_ARITHMETIC,
    FAULT_BOUNDS, FAULT_WRONG_VARIANT, OFF_BINARY_HEADERS_PTR, OFF_BINARY_CAPS_PTR, OFF_BINS_LEN_DIRTY, OFF_VECS_LEN_DIRTY, OFF_BORROWED_TEXTS, OFF_BORROWED_TEXTS_LEN, OFF_CONST_TEXT_INDEX, OFF_FAULT, OFF_LIVE_BYTES, OFF_MAP_KEY_TMP, OFF_MAP_SCALAR_HEADERS_PTR, OFF_MEMORY_LIMIT, OFF_VEC_HEADERS_PTR,
    OFF_VEC_TMP, OFF_WIDE_TMP, WIDE_OP_ADD, WIDE_OP_DIV, WIDE_OP_GE, WIDE_OP_GT, WIDE_OP_LE,
    WIDE_OP_LT, WIDE_OP_MUL, WIDE_OP_NE, WIDE_OP_NEG, WIDE_OP_REM, WIDE_OP_SHL, WIDE_OP_SHR,
    WIDE_OP_SIGNED_FLAG, WIDE_OP_SUB,
};

/// Pack a single Cranelift scalar slot value into an `I64` for ABI or sum payload storage.
pub(super) fn pack_slot_to_i64(builder: &mut FunctionBuilder, val: ClifVal, ty: types::Type) -> ClifVal {
    match ty {
        types::I64 => val,
        types::I8 | types::I32 => builder.ins().uextend(types::I64, val),
        types::F32 => {
            let bits = builder.ins().bitcast(types::I32, MemFlags::new(), val);
            builder.ins().uextend(types::I64, bits)
        }
        types::F64 => builder.ins().bitcast(types::I64, MemFlags::new(), val),
        _ => unreachable!("unsupported JIT slot type {ty:?}"),
    }
}

/// Unpack a raw `I64` slot from ABI or sum payload storage into its typed Cranelift scalar.
pub(super) fn unpack_slot_from_i64(builder: &mut FunctionBuilder, raw: ClifVal, ty: types::Type) -> ClifVal {
    match ty {
        types::I64 => raw,
        types::I8 => builder.ins().ireduce(types::I8, raw),
        types::I32 => builder.ins().ireduce(types::I32, raw),
        types::F32 => {
            let bits = builder.ins().ireduce(types::I32, raw);
            builder.ins().bitcast(types::F32, MemFlags::new(), bits)
        }
        types::F64 => builder.ins().bitcast(types::F64, MemFlags::new(), raw),
        _ => unreachable!("unsupported JIT slot type {ty:?}"),
    }
}

#[inline]
fn load_packed_scalar_typed(
    builder: &mut FunctionBuilder,
    elem: &ValueShape,
    stride: u8,
    signed: bool,
    addr: ClifVal,
) -> ClifVal {
    match (elem, stride, signed) {
        (ValueShape::Float(FloatKind::F32), 4, _) => {
            builder.ins().load(types::F32, MemFlags::trusted(), addr, 0)
        }
        (ValueShape::Char, 4, _) => {
            builder.ins().load(types::I32, MemFlags::trusted(), addr, 0)
        }
        (_, 1, false) => builder.ins().uload8(types::I64, MemFlags::trusted(), addr, 0),
        (_, 1, true) => builder.ins().sload8(types::I64, MemFlags::trusted(), addr, 0),
        (_, 2, false) => builder.ins().uload16(types::I64, MemFlags::trusted(), addr, 0),
        (_, 2, true) => builder.ins().sload16(types::I64, MemFlags::trusted(), addr, 0),
        (_, 4, false) => builder.ins().uload32(MemFlags::trusted(), addr, 0),
        (_, 4, true) => builder.ins().sload32(MemFlags::trusted(), addr, 0),
        _ => unreachable!("invalid packed scalar stride {stride}"),
    }
}

#[inline]
fn load_packed_scalar_i64(
    builder: &mut FunctionBuilder,
    stride: u8,
    signed: bool,
    addr: ClifVal,
) -> ClifVal {
    match (stride, signed) {
        (1, false) => builder.ins().uload8(types::I64, MemFlags::trusted(), addr, 0),
        (1, true) => builder.ins().sload8(types::I64, MemFlags::trusted(), addr, 0),
        (2, false) => builder.ins().uload16(types::I64, MemFlags::trusted(), addr, 0),
        (2, true) => builder.ins().sload16(types::I64, MemFlags::trusted(), addr, 0),
        (4, false) => builder.ins().uload32(MemFlags::trusted(), addr, 0),
        (4, true) => builder.ins().sload32(MemFlags::trusted(), addr, 0),
        _ => unreachable!("invalid packed scalar stride {stride}"),
    }
}

#[inline]
fn store_packed_scalar(
    builder: &mut FunctionBuilder,
    stride: u8,
    val: ClifVal,
    ty: types::Type,
    addr: ClifVal,
) {
    if ty == types::F32 {
        builder.ins().store(MemFlags::trusted(), val, addr, 0);
        return;
    }
    let w = pack_slot_to_i64(builder, val, ty);
    match stride {
        1 => { builder.ins().istore8(MemFlags::trusted(), w, addr, 0); }
        2 => { builder.ins().istore16(MemFlags::trusted(), w, addr, 0); }
        4 => { builder.ins().istore32(MemFlags::trusted(), w, addr, 0); }
        _ => unreachable!("invalid packed scalar stride {stride}"),
    }
}

/// Branch to `fault_block(fault_code)` if `cond` is non-zero; otherwise continue in a fresh block.
pub(super) fn trap_if(
    builder: &mut FunctionBuilder,
    cond: ClifVal,
    fault_block: Block,
    fault_code: u32,
) {
    let trap_blk = builder.create_block();
    builder.set_cold_block(trap_blk);
    let cont = builder.create_block();
    builder.ins().brif(cond, trap_blk, &[], cont, &[]);
    builder.seal_block(trap_blk);
    builder.switch_to_block(trap_blk);
    let code = builder.ins().iconst(types::I8, i64::from(fault_code));
    builder.ins().jump(fault_block, &[code]);
    builder.seal_block(cont);
    builder.switch_to_block(cont);
}

pub(super) fn sequence_header(builder: &mut FunctionBuilder, ctx: ClifVal, handle: ClifVal, offset: i32) -> ClifVal {
    let ptr_ty = builder.func.dfg.value_type(ctx);
    let headers = builder.ins().load(ptr_ty, MemFlags::trusted(), ctx, offset);
    let offset = builder.ins().ishl_imm(handle, 4);
    builder.ins().iadd(headers, offset)
}

pub(super) fn check_ctx_fault(builder: &mut FunctionBuilder, ctx_ptr: ClifVal, fault_block: Block) {
    let fault = builder.ins().load(types::I32, MemFlags::trusted(), ctx_ptr, OFF_FAULT);
    let has_fault = builder.ins().icmp_imm(IntCC::NotEqual, fault, 0);
    let cont = builder.create_block();
    let code = builder.ins().ireduce(types::I8, fault);
    builder.ins().brif(has_fault, fault_block, &[code], cont, &[]);
    builder.seal_block(cont);
    builder.switch_to_block(cont);
}

fn lower_map_key(builder: &mut FunctionBuilder, shape: &ValueShape, key: ClifVal, insert: bool,
    ctx: ClifVal, fault_block: Block, helpers: &mut RuntimeHelperRefs<'_>) -> ClifVal {
    if *shape == ValueShape::HeapText {
        let ptr_ty = builder.func.dfg.value_type(ctx);
        let cset_ptr = builder.ins().load(ptr_ty, MemFlags::trusted(), ctx, OFF_CONST_TEXT_INDEX);
        let has_cset = builder.ins().icmp_imm(IntCC::NotEqual, cset_ptr, 0);
        let is_const = builder.ins().icmp_imm(IntCC::SignedLessThan, key, 0);
        let can_fast = builder.ins().band(has_cset, is_const);

        let fast_blk = builder.create_block();
        let slow_blk = builder.create_block();
        builder.set_cold_block(slow_blk);
        let merge_blk = builder.create_block();
        let merge_h = builder.append_block_param(merge_blk, types::I64);

        builder.ins().brif(can_fast, fast_blk, &[], slow_blk, &[]);

        builder.switch_to_block(fast_blk);
        builder.seal_block(fast_blk);
        let flip = builder.ins().iconst(types::I64, (CONST_TEXT_TAG | CONST_MAP_KEY_BIT) as i64);
        let fast_h = builder.ins().bxor(key, flip);
        builder.ins().jump(merge_blk, &[fast_h]);

        builder.switch_to_block(slow_blk);
        builder.seal_block(slow_blk);
        let create = builder.ins().iconst(types::I8, i64::from(insert));
        let call = helpers.call_map_string_key(builder, &[ctx, key, create]);
        let slow_h = builder.inst_results(call)[0];
        check_ctx_fault(builder, ctx, fault_block);
        builder.ins().jump(merge_blk, &[slow_h]);

        builder.switch_to_block(merge_blk);
        builder.seal_block(merge_blk);
        merge_h
    } else {
        let ty = builder.func.dfg.value_type(key);
        pack_slot_to_i64(builder, key, ty)
    }
}

fn lower_map_key_slots(
    builder: &mut FunctionBuilder,
    shape: &ValueShape,
    vals: &[ClifVal],
    insert: bool,
    ctx: ClifVal,
    fault_block: Block,
    helpers: &mut RuntimeHelperRefs<'_>,
    out: &mut Vec<ClifVal>,
) -> Result<usize, String> {
    match shape {
        ValueShape::Array(elem, len) if super::is_inline_array(elem, *len) => {
            let mut cursor = 0usize;
            for _ in 0..*len {
                cursor += lower_map_key_slots(builder, elem, &vals[cursor..], insert, ctx, fault_block, helpers, out)?;
            }
            Ok(cursor)
        }
        ValueShape::Struct { fields, .. } => {
            let mut cursor = 0usize;
            for (_, fs) in fields {
                cursor += lower_map_key_slots(builder, fs, &vals[cursor..], insert, ctx, fault_block, helpers, out)?;
            }
            Ok(cursor)
        }
        _ => {
            let key = *vals.first().ok_or("missing map key slot")?;
            out.push(lower_map_key(builder, shape, key, insert, ctx, fault_block, helpers));
            Ok(1)
        }
    }
}

fn map_key_text_slot_offsets(shape: &ValueShape, base: usize, out: &mut Vec<usize>) -> usize {
    match shape {
        ValueShape::HeapText => {
            out.push(base);
            1
        }
        ValueShape::Array(elem, len) if super::is_inline_array(elem, *len) => {
            let mut cursor = 0usize;
            for _ in 0..*len {
                cursor += map_key_text_slot_offsets(elem, base + cursor, out);
            }
            cursor
        }
        ValueShape::Struct { fields, .. } => {
            let mut cursor = 0usize;
            for (_, fs) in fields {
                cursor += map_key_text_slot_offsets(fs, base + cursor, out);
            }
            cursor
        }
        _ => 1,
    }
}

fn element_clone_id(builder: &mut FunctionBuilder, sequence: &ValueShape, shapes: &mut Vec<ValueShape>) -> Result<ClifVal, String> {
    let elem = sequence.sequence_element().map_err(|e| e.0)?;
    let id = if needs_deep_clone(elem) { intern_clone_shape(shapes, elem) } else { u32::MAX };
    Ok(builder.ins().iconst(types::I32, i64::from(id)))
}

#[inline]
pub(super) fn pack_tagged_option_vals(
    builder: &mut FunctionBuilder,
    inner: &ValueShape,
    tag: ClifVal,
    payload_i64s: &[ClifVal],
) -> Vec<ClifVal> {
    if super::has_u64_max_niche(inner) {
        let neg1 = builder.ins().iconst(types::I64, -1);
        vec![builder.ins().select(tag, payload_i64s[0], neg1)]
    } else if super::is_niche_bool_option_inner(inner) {
        let b = builder.ins().ireduce(types::I8, payload_i64s[0]);
        let two = builder.ins().iconst(types::I8, 2);
        vec![builder.ins().select(tag, b, two)]
    } else {
        let mut out = Vec::with_capacity(1 + payload_i64s.len());
        out.push(tag);
        out.extend_from_slice(payload_i64s);
        out
    }
}

fn scalar_variant_mask(variants: &[(String, Option<ValueShape>)]) -> Option<u64> {
    if variants.len() > u64::BITS as usize { return None; }
    Some(variants.iter().enumerate().fold(0, |mask, (i, (_, payload))| {
        let needs_managed = payload
            .as_ref()
            .is_some_and(|p| needs_deep_clone(p) || super::is_enum_cold_payload_in(variants, p));
        if needs_managed { mask } else { mask | (1u64 << i) }
    }))
}

/// Recognize scalar alternatives before spilling slots to the runtime. MapGet
/// wraps the stored value in Option, so its inner tag is in a packed slot.
fn scalar_arm(builder: &mut FunctionBuilder, shape: &ValueShape, slots: &[ClifVal]) -> Option<ClifVal> {
    let &tag = slots.first()?;
    match shape {
        ValueShape::Option(payload) => {
            if super::has_u64_max_niche(payload) {
                return Some(builder.ins().icmp_imm(IntCC::Equal, tag, -1));
            }
            if super::is_niche_bool_option_inner(payload) {
                return None;
            }
            let absent = builder.ins().icmp_imm(IntCC::Equal, tag, 0);
            if let Some(inner) = scalar_arm(builder, payload, &slots[1..]) {
                let present = builder.ins().icmp_imm(IntCC::Equal, tag, 1);
                let scalar = builder.ins().band(present, inner);
                Some(builder.ins().bor(absent, scalar))
            } else { Some(absent) }
        }
        ValueShape::Result(ok, err) if !needs_deep_clone(ok) || !needs_deep_clone(err) => {
            Some(builder.ins().icmp_imm(IntCC::Equal, tag, i64::from(needs_deep_clone(ok))))
        }
        ValueShape::Enum { variants, .. } => {
            let mask = scalar_variant_mask(variants)?;
            match mask.count_ones() {
                0 => None,
                1 => Some(builder.ins().icmp_imm(IntCC::Equal, tag, i64::from(mask.trailing_zeros()))),
                2 => {
                    let low = builder.ins().icmp_imm(IntCC::Equal, tag, i64::from(mask.trailing_zeros()));
                    let high = builder.ins().icmp_imm(IntCC::Equal, tag, i64::from(63 - mask.leading_zeros()));
                    Some(builder.ins().bor(low, high))
                }
                _ => {
                    let bits = builder.ins().iconst(types::I64, mask as i64);
                    let shifted = builder.ins().ushr(bits, tag);
                    let bit = builder.ins().band_imm(shifted, 1);
                    let scalar = builder.ins().icmp_imm(IntCC::NotEqual, bit, 0);
                    let valid = builder.ins().icmp_imm(IntCC::UnsignedLessThan, tag, variants.len() as i64);
                    Some(builder.ins().band(valid, scalar))
                }
            }
        }
        _ => None,
    }
}

fn lower_deep_clone(
    builder: &mut FunctionBuilder,
    shape: &ValueShape,
    src_vals: &[ClifVal],
    ctx_ptr: ClifVal,
    fault_block: Block,
    helpers: &mut RuntimeHelperRefs<'_>,
    clone_shapes: &mut Vec<ValueShape>,
) -> Result<Vec<ClifVal>, String> {
    let layout = ShapeLayout::of(shape).ok_or("unsupported deep clone shape")?;
    let merge = scalar_arm(builder, shape, src_vals).map(|scalar| {
        let done = builder.create_block();
        for &ty in &layout.slots { builder.append_block_param(done, ty); }
        let managed = builder.create_block();
        builder.ins().brif(scalar, done, src_vals, managed, &[]);
        builder.seal_block(managed);
        builder.switch_to_block(managed);
        done
    });
    store_slots(builder, ctx_ptr, OFF_VEC_TMP, src_vals, &layout.slots);
    let shape_id = intern_clone_shape(clone_shapes, shape);
    let sid = builder.ins().iconst(types::I32, i64::from(shape_id));
    helpers.call_deep_clone(builder, &[ctx_ptr, sid]);
    check_ctx_fault(builder, ctx_ptr, fault_block);
    let mut out = Vec::with_capacity(layout.slots.len());
    for (i, &ty) in layout.slots.iter().enumerate() {
        let raw = load_slot(builder, ctx_ptr, OFF_VEC_TMP, (i as i32) * 8);
        out.push(unpack_slot_from_i64(builder, raw, ty));
    }
    if let Some(done) = merge {
        builder.ins().jump(done, &out);
        builder.seal_block(done);
        builder.switch_to_block(done);
        return Ok(builder.block_params(done).to_vec());
    }
    Ok(out)
}

/// `P0-1 × P0-4` Cranelift IR empty-slice diamond guardrail: checks `(w1 & 0xFFFF_FFFF) == 0`
/// BEFORE dereferencing `vec_headers[w0]`, returning `(null, 0)` on empty `(u64::MAX, 0)` slices
/// and `(vec_headers[w0].ptr + start * elem_byte_stride, len)` on non-empty slices.
pub(super) fn load_slice_view_guarded(
    builder: &mut FunctionBuilder,
    ctx_ptr: ClifVal,
    elem: &ValueShape,
    w0: ClifVal,
    w1: ClifVal,
) -> Result<(ClifVal, ClifVal), String> {
    let ptr_ty = builder.func.dfg.value_type(ctx_ptr);
    let len = builder.ins().band_imm(w1, 0xFFFF_FFFF);
    let non_empty_blk = builder.create_block();
    let join_blk = builder.create_block();
    let out_ptr = builder.append_block_param(join_blk, ptr_ty);
    let null_ptr = builder.ins().iconst(ptr_ty, 0);
    builder.ins().brif(len, non_empty_blk, &[], join_blk, &[null_ptr]);

    builder.switch_to_block(non_empty_blk);
    builder.seal_block(non_empty_blk);
    let hdr = sequence_header(builder, ctx_ptr, w0, OFF_VEC_HEADERS_PTR);
    let base_ptr = builder.ins().load(ptr_ty, MemFlags::trusted(), hdr, 0);
    let start = builder.ins().ushr_imm(w1, 32);
    let byte_stride = super::slice_elem_byte_stride(elem).ok_or("unsupported slice elem")?;
    let byte_off = if byte_stride == 1 {
        start
    } else if (byte_stride as u64).is_power_of_two() {
        builder.ins().ishl_imm(start, (byte_stride as u64).trailing_zeros() as i64)
    } else {
        builder.ins().imul_imm(start, byte_stride)
    };
    let off_ptr = if ptr_ty == types::I64 {
        byte_off
    } else {
        builder.ins().ireduce(ptr_ty, byte_off)
    };
    let slice_ptr = builder.ins().iadd(base_ptr, off_ptr);
    builder.ins().jump(join_blk, &[slice_ptr]);

    builder.switch_to_block(join_blk);
    builder.seal_block(join_blk);
    Ok((out_ptr, len))
}

pub(super) fn lower_clone_value(
    builder: &mut FunctionBuilder,
    shape: &ValueShape,
    src_vals: &[ClifVal],
    ctx_ptr: ClifVal,
    fault_block: Block,
    helpers: &mut RuntimeHelperRefs<'_>,
    clone_shapes: &mut Vec<ValueShape>,
) -> Result<Vec<ClifVal>, String> {
    match shape {
        ValueShape::Struct { .. } if super::is_json_shape(shape) => {
            Ok(src_vals.to_vec())
        }
        ValueShape::Binary => {
            let call = helpers.call_binary_clone(builder, &[ctx_ptr, src_vals[0]]);
            let h = builder.inst_results(call)[0];
            check_ctx_fault(builder, ctx_ptr, fault_block);
            Ok(vec![h])
        }
        ValueShape::Array(elem, len) if super::is_inline_array(elem, *len) => {
            if !needs_deep_clone(elem) {
                return Ok(src_vals.to_vec());
            }
            let es = super::slot_count(elem).ok_or("unsupported inline array elem")?;
            let mut out = Vec::with_capacity(*len * es);
            for i in 0..*len {
                let sub = lower_clone_value(
                    builder,
                    elem,
                    &src_vals[i * es..(i + 1) * es],
                    ctx_ptr,
                    fault_block,
                    helpers,
                    clone_shapes,
                )?;
                out.extend(sub);
            }
            Ok(out)
        }
        ValueShape::Slice(elem) => {
            if needs_deep_clone(elem) {
                return lower_deep_clone(
                    builder,
                    shape,
                    src_vals,
                    ctx_ptr,
                    fault_block,
                    helpers,
                    clone_shapes,
                );
            }
            let w0 = src_vals[0];
            let w1 = src_vals[1];
            let slen = builder.ins().band_imm(w1, 0xFFFF_FFFF);
            let freeze_blk = builder.create_block();
            let done_blk = builder.create_block();
            builder.ins().brif(slen, freeze_blk, &[], done_blk, &[]);
            builder.switch_to_block(freeze_blk);
            builder.seal_block(freeze_blk);
            let hdr = sequence_header(builder, ctx_ptr, w0, OFF_VEC_HEADERS_PTR);
            let z64 = builder.ins().iconst(types::I64, 0);
            builder.ins().istore32(MemFlags::trusted(), z64, hdr, 12);
            builder.ins().jump(done_blk, &[]);
            builder.switch_to_block(done_blk);
            builder.seal_block(done_blk);
            Ok(vec![w0, w1])
        }
        ValueShape::Vector(elem) | ValueShape::Array(elem, _)
            if !needs_deep_clone(elem) =>
        {
            let call = helpers.call_vec_clone(builder, &[ctx_ptr, src_vals[0]]);
            let h = builder.inst_results(call)[0];
            check_ctx_fault(builder, ctx_ptr, fault_block);
            Ok(vec![h])
        }
        ValueShape::Map(_) => {
            let call = helpers.call_map_clone(builder, &[ctx_ptr, src_vals[0]]);
            let h = builder.inst_results(call)[0];
            check_ctx_fault(builder, ctx_ptr, fault_block);
            Ok(vec![h])
        }
        ValueShape::Text | ValueShape::HeapText => {
            Ok(vec![emit_text_clone_fast(builder, ctx_ptr, src_vals[0], fault_block, helpers)])
        }
        _ if needs_deep_clone(shape) => lower_deep_clone(
            builder,
            shape,
            src_vals,
            ctx_ptr,
            fault_block,
            helpers,
            clone_shapes,
        ),
        _ => Ok(src_vals.to_vec()),
    }
}

#[derive(Clone, Copy, Default)]
pub(super) struct IndexRead {
    pub view: Option<(ClifVal, ClifVal)>,
    pub guarded: bool,
    pub same_elem_base: Option<Reg>,
    pub elide_clone: bool,
    pub lens_in_place: bool,
    pub concat_key_pair: Option<(ClifVal, ClifVal)>,
}

/// Lower a non-Call, non-Phi MIR operation, writing its defined register(s) into `regs`.
pub(super) fn lower_op(
    builder: &mut FunctionBuilder,
    func: &Function,
    op: &Op,
    regs: &mut [Vec<ClifVal>],
    const_ints: &[Option<u64>],
    ctx_ptr: ClifVal,
    fault_block: Block,
    helpers: &mut RuntimeHelperRefs<'_>,
    moved: bool,
    const_texts: &mut Vec<String>,
    const_bytes: &mut Vec<std::sync::Arc<[u8]>>,
    clone_shapes: &mut Vec<ValueShape>,
    index_read: IndexRead,
) -> Result<(), String> {
    match op {
        Op::VecPop { dest, updated, source } => {
            let ValueShape::Vector(elem) = &func.kinds[source.0] else {
                return Err("VecPop source is not Vector".into());
            };
            let elem_layout = ShapeLayout::of(elem).ok_or("unsupported vec elem")?;
            let nslots = elem_layout.slots.len();
            if moved && nslots >= 1 {
                let h = regs[source.0][0];
                let ptr_ty = builder.func.dfg.value_type(ctx_ptr);
                let hdrs = builder.ins().load(ptr_ty, MemFlags::trusted(), ctx_ptr, OFF_VEC_HEADERS_PTR);
                let h_off = builder.ins().ishl_imm(h, 4);
                let hdr_addr = builder.ins().iadd(hdrs, h_off);
                let fast_cap = builder.ins().uload32(MemFlags::trusted(), hdr_addr, 12);
                let fast_blk = builder.create_block();
                let slow_blk = builder.create_block();
                builder.set_cold_block(slow_blk);
                let some_blk = builder.create_block();
                let none_blk = builder.create_block();
                let done_blk = builder.create_block();
                builder.append_block_param(done_blk, types::I8);
                for _ in 0..nslots {
                    builder.append_block_param(done_blk, types::I64);
                }
                // Shared slice views have fast_cap == 0 and route through jit_vec_pop
                // so header.len stays synced and owned elements are detached cleanly.
                builder.ins().brif(fast_cap, fast_blk, &[], slow_blk, &[]);

                builder.switch_to_block(fast_blk);
                builder.seal_block(fast_blk);
                let cur_len = builder.ins().uload32(MemFlags::trusted(), hdr_addr, 8);
                builder.ins().brif(cur_len, some_blk, &[], none_blk, &[]);

                builder.switch_to_block(some_blk);
                builder.seal_block(some_blk);
                let new_len = builder.ins().iadd_imm(cur_len, -1);
                builder.ins().istore32(MemFlags::trusted(), new_len, hdr_addr, 8);
                let dirty1 = builder.ins().iconst(types::I8, 1);
                builder.ins().store(MemFlags::trusted(), dirty1, ctx_ptr, OFF_VECS_LEN_DIRTY);
                let data_ptr = builder.ins().load(types::I64, MemFlags::trusted(), hdr_addr, 0);
                let one = builder.ins().iconst(types::I8, 1);
                let mut some_args = Vec::with_capacity(1 + nslots);
                some_args.push(one);
                if let Some((stride, signed)) = super::packed_stride_info(elem) {
                    let shift = stride.trailing_zeros() as i64;
                    let byte_off = if shift == 0 { new_len } else { builder.ins().ishl_imm(new_len, shift) };
                    let elem_addr = builder.ins().iadd(data_ptr, byte_off);
                    some_args.push(load_packed_scalar_i64(builder, stride, signed, elem_addr));
                } else {
                    let base_idx = if nslots == 1 {
                        new_len
                    } else {
                        builder.ins().imul_imm(new_len, nslots as i64)
                    };
                    let byte_off = builder.ins().ishl_imm(base_idx, 3);
                    let elem_addr = builder.ins().iadd(data_ptr, byte_off);
                    for i in 0..nslots {
                        some_args.push(builder.ins().load(types::I64, MemFlags::trusted(), elem_addr, (i as i32) * 8));
                    }
                }
                builder.ins().jump(done_blk, &some_args);

                builder.switch_to_block(none_blk);
                builder.seal_block(none_blk);
                let zero_i8 = builder.ins().iconst(types::I8, 0);
                let zero_i64 = builder.ins().iconst(types::I64, 0);
                let mut none_args = Vec::with_capacity(1 + nslots);
                none_args.push(zero_i8);
                for _ in 0..nslots {
                    none_args.push(zero_i64);
                }
                builder.ins().jump(done_blk, &none_args);

                builder.switch_to_block(slow_blk);
                builder.seal_block(slow_blk);
                let m_flag = builder.ins().iconst(types::I8, 1);
                let _call = helpers.call_vec_pop(builder, &[ctx_ptr, h, m_flag]);
                check_ctx_fault(builder, ctx_ptr, fault_block);
                let raw_tag = builder.ins().load(types::I64, MemFlags::trusted(), ctx_ptr, OFF_WIDE_TMP);
                let tag = builder.ins().ireduce(types::I8, raw_tag);
                let mut slow_args = Vec::with_capacity(1 + nslots);
                slow_args.push(tag);
                for i in 0..nslots {
                    slow_args.push(load_slot(builder, ctx_ptr, OFF_VEC_TMP, (i as i32) * 8));
                }
                builder.ins().jump(done_blk, &slow_args);

                builder.switch_to_block(done_blk);
                builder.seal_block(done_blk);
                regs[updated.0] = vec![h];
                let raw_opt = builder.block_params(done_blk).to_vec();
                regs[dest.0] = pack_tagged_option_vals(builder, elem, raw_opt[0], &raw_opt[1..]);
                return Ok(());
            }
            let m_flag = builder.ins().iconst(types::I8, i64::from(moved));
            let call = helpers.call_vec_pop(builder, &[ctx_ptr, regs[source.0][0], m_flag]);
            let new_h = builder.inst_results(call)[0];
            check_ctx_fault(builder, ctx_ptr, fault_block);
            regs[updated.0] = vec![new_h];
            let raw_tag = builder.ins().load(types::I64, MemFlags::trusted(), ctx_ptr, OFF_WIDE_TMP);
            let tag = builder.ins().ireduce(types::I8, raw_tag);
            let mut payload_vals = Vec::with_capacity(elem_layout.slots.len());
            for i in 0..elem_layout.slots.len() {
                payload_vals.push(load_slot(builder, ctx_ptr, OFF_VEC_TMP, (i as i32) * 8));
            }
            regs[dest.0] = pack_tagged_option_vals(builder, elem, tag, &payload_vals);
            return Ok(());
        }
        Op::VecRemove { dest, updated, source, index } => {
            let ValueShape::Vector(elem) = &func.kinds[source.0] else {
                return Err("VecRemove source is not Vector".into());
            };
            let elem_layout = ShapeLayout::of(elem).ok_or("unsupported vec elem")?;
            let is_signed = i64::from(shape_is_signed_int(&func.kinds[index.0]));
            let s_flag = builder.ins().iconst(types::I8, is_signed);
            let m_flag = builder.ins().iconst(types::I8, i64::from(moved));
            let call = helpers.call_vec_remove(builder,
                &[ctx_ptr, regs[source.0][0], regs[index.0][0], s_flag, m_flag],
            );
            let new_h = builder.inst_results(call)[0];
            check_ctx_fault(builder, ctx_ptr, fault_block);
            regs[updated.0] = vec![new_h];
            let mut elem_vals = Vec::with_capacity(elem_layout.slots.len());
            for (i, &ty) in elem_layout.slots.iter().enumerate() {
                let raw = load_slot(builder, ctx_ptr, OFF_VEC_TMP, (i as i32) * 8);
                elem_vals.push(unpack_slot_from_i64(builder, raw, ty));
            }
            regs[dest.0] = elem_vals;
            return Ok(());
        }
        Op::MapRemove { dest, updated, source, key } => {
            let (k_shape, v_shape) = func.kinds[source.0].map_parts().map_err(|e| e.0)?;
            let k_layout = ShapeLayout::of(k_shape).ok_or("unsupported map key")?;
            let v_layout = ShapeLayout::of(v_shape).ok_or("unsupported map val")?;
            let m_flag = builder.ins().iconst(types::I8, i64::from(moved));
            if k_layout.slots.len() > 1 {
                let mut pk_slots = Vec::with_capacity(k_layout.slots.len());
                lower_map_key_slots(builder, k_shape, &regs[key.0], false, ctx_ptr, fault_block, helpers, &mut pk_slots)?;
                for (i, pk) in pk_slots.into_iter().enumerate() {
                    store_slot(builder, ctx_ptr, OFF_MAP_KEY_TMP, (i as i32) * 8, pk);
                }
                let call = helpers.call_map_remove_tmp(builder, &[ctx_ptr, regs[source.0][0], m_flag]);
                let new_h = builder.inst_results(call)[0];
                check_ctx_fault(builder, ctx_ptr, fault_block);
                regs[updated.0] = vec![new_h];
                let raw_tag = builder.ins().load(types::I64, MemFlags::trusted(), ctx_ptr, OFF_WIDE_TMP);
                let tag = builder.ins().ireduce(types::I8, raw_tag);
                let mut payload_vals = Vec::with_capacity(v_layout.slots.len());
                for i in 0..v_layout.slots.len() {
                    payload_vals.push(load_slot(builder, ctx_ptr, OFF_VEC_TMP, (i as i32) * 8));
                }
                regs[dest.0] = pack_tagged_option_vals(builder, v_shape, tag, &payload_vals);
                return Ok(());
            }
            if *k_shape == ValueShape::HeapText {
                let text_key = regs[key.0][0];
                if v_layout.slots.len() == 1 {
                    let call = helpers.call_map_remove_text1(builder, &[ctx_ptr, regs[source.0][0], text_key, m_flag]);
                    let new_h = builder.inst_results(call)[0];
                    check_ctx_fault(builder, ctx_ptr, fault_block);
                    regs[updated.0] = vec![new_h];
                    let raw_tag = builder.ins().load(types::I64, MemFlags::trusted(), ctx_ptr, OFF_WIDE_TMP);
                    let tag = builder.ins().ireduce(types::I8, raw_tag);
                    let val = builder.ins().load(types::I64, MemFlags::trusted(), ctx_ptr, OFF_WIDE_TMP + 8);
                    regs[dest.0] = pack_tagged_option_vals(builder, v_shape, tag, &[val]);
                } else {
                    let call = helpers.call_map_remove_text_tmp(builder, &[ctx_ptr, regs[source.0][0], text_key, m_flag]);
                    let new_h = builder.inst_results(call)[0];
                    check_ctx_fault(builder, ctx_ptr, fault_block);
                    regs[updated.0] = vec![new_h];
                    let raw_tag = builder.ins().load(types::I64, MemFlags::trusted(), ctx_ptr, OFF_WIDE_TMP);
                    let tag = builder.ins().ireduce(types::I8, raw_tag);
                    let mut payload_vals = Vec::with_capacity(v_layout.slots.len());
                    for i in 0..v_layout.slots.len() {
                        payload_vals.push(load_slot(builder, ctx_ptr, OFF_VEC_TMP, (i as i32) * 8));
                    }
                    regs[dest.0] = pack_tagged_option_vals(builder, v_shape, tag, &payload_vals);
                }
                return Ok(());
            }
            let mut pk_slots = Vec::with_capacity(1);
            lower_map_key_slots(builder, k_shape, &regs[key.0], false, ctx_ptr, fault_block, helpers, &mut pk_slots)?;
            let pk = pk_slots[0];
            if v_layout.slots.len() == 1 {
                let call = helpers.call_map_remove1(builder, &[ctx_ptr, regs[source.0][0], pk, m_flag]);
                let new_h = builder.inst_results(call)[0];
                check_ctx_fault(builder, ctx_ptr, fault_block);
                regs[updated.0] = vec![new_h];
                let raw_tag = builder.ins().load(types::I64, MemFlags::trusted(), ctx_ptr, OFF_WIDE_TMP);
                let tag = builder.ins().ireduce(types::I8, raw_tag);
                let val = builder.ins().load(types::I64, MemFlags::trusted(), ctx_ptr, OFF_WIDE_TMP + 8);
                regs[dest.0] = pack_tagged_option_vals(builder, v_shape, tag, &[val]);
            } else {
                store_slot(builder, ctx_ptr, OFF_MAP_KEY_TMP, 0, pk);
                let call = helpers.call_map_remove_tmp(builder, &[ctx_ptr, regs[source.0][0], m_flag]);
                let new_h = builder.inst_results(call)[0];
                check_ctx_fault(builder, ctx_ptr, fault_block);
                regs[updated.0] = vec![new_h];
                let raw_tag = builder.ins().load(types::I64, MemFlags::trusted(), ctx_ptr, OFF_WIDE_TMP);
                let tag = builder.ins().ireduce(types::I8, raw_tag);
                let mut payload_vals = Vec::with_capacity(v_layout.slots.len());
                for i in 0..v_layout.slots.len() {
                    payload_vals.push(load_slot(builder, ctx_ptr, OFF_VEC_TMP, (i as i32) * 8));
                }
                regs[dest.0] = pack_tagged_option_vals(builder, v_shape, tag, &payload_vals);
            }
            return Ok(());
        }
        _ => {}
    }
    if let Some((dest, vals)) = lower_single_op(
        builder,
        func,
        op,
        regs,
        const_ints,
        ctx_ptr,
        fault_block,
        helpers,
        moved,
        const_texts,
        const_bytes,
        clone_shapes,
        index_read,
    )? {
        regs[dest.0] = vals;
    }
    Ok(())
}

fn lower_single_op(
    builder: &mut FunctionBuilder,
    func: &Function,
    op: &Op,
    regs: &[Vec<ClifVal>],
    const_ints: &[Option<u64>],
    ctx_ptr: ClifVal,
    fault_block: Block,
    helpers: &mut RuntimeHelperRefs<'_>,
    moved: bool,
    const_texts: &mut Vec<String>,
    const_bytes: &mut Vec<std::sync::Arc<[u8]>>,
    clone_shapes: &mut Vec<ValueShape>,
    index_read: IndexRead,
) -> Result<Option<(Reg, Vec<ClifVal>)>, String> {
    match op {
        Op::Const { dest, value } => {
            let shape = &func.kinds[dest.0];
            if let (ValueShape::Text | ValueShape::HeapText, Value::Text(s)) = (shape, value) {
                let id = if let Some(pos) = const_texts.iter().position(|existing| existing == s) {
                    pos as u64
                } else {
                    let pos = const_texts.len() as u64;
                    const_texts.push(s.clone());
                    pos
                };
                let handle = builder.ins().iconst(types::I64, (id | CONST_TEXT_TAG) as i64);
                return Ok(Some((*dest, vec![handle])));
            }
            if let (ValueShape::Binary, Value::Bytes(bytes)) = (shape, value) {
                let id = if let Some(pos) = const_bytes.iter().position(|existing| existing.as_ref() == bytes.as_slice()) {
                    pos as u64
                } else {
                    let pos = const_bytes.len() as u64;
                    const_bytes.push(std::sync::Arc::<[u8]>::from(bytes.as_slice()));
                    pos
                };
                let id_val = builder.ins().iconst(types::I64, id as i64);
                let call = helpers.call_binary_from_const(builder, &[ctx_ptr, id_val]);
                let handle = builder.inst_results(call)[0];
                check_ctx_fault(builder, ctx_ptr, fault_block);
                return Ok(Some((*dest, vec![handle])));
            }
            let layout = ShapeLayout::of(shape).ok_or("unsupported const shape")?;
            if let (ValueShape::Enum { variants, .. }, Value::Variant { tag, payload: Some(p) }) = (shape, value) {
                if let Some((_, Some(ps))) = variants.get(*tag as usize) {
                    if super::is_enum_cold_payload_in(variants, ps) {
                        let p_layout = ShapeLayout::of(ps).ok_or("unsupported cold enum const payload")?;
                        let mut p_raw = Vec::with_capacity(p_layout.slots.len());
                        encode_value(ps, p, &mut p_raw).ok_or("failed to encode cold enum const payload")?;
                        let p_vals: Vec<ClifVal> = p_raw
                            .into_iter()
                            .zip(p_layout.slots.iter().copied())
                            .map(|(bits, ty)| {
                                let c = builder.ins().iconst(types::I64, bits as i64);
                                unpack_slot_from_i64(builder, c, ty)
                            })
                            .collect();
                        store_slots(builder, ctx_ptr, OFF_VEC_TMP, &p_vals, &p_layout.slots);
                        let es = builder.ins().iconst(types::I32, p_layout.slots.len() as i64);
                        let one64 = builder.ins().iconst(types::I64, 1);
                        let sid = if needs_deep_clone(ps) { intern_clone_shape(clone_shapes, ps) } else { u32::MAX };
                        let shape_id_v = builder.ins().iconst(types::I32, i64::from(sid));
                        let one8 = builder.ins().iconst(types::I8, 1);
                        let call = helpers.call_vec_from_inline_tmp(builder, &[ctx_ptr, es, one64, one64, shape_id_v, one8]);
                        let vec_h = builder.inst_results(call)[0];
                        check_ctx_fault(builder, ctx_ptr, fault_block);
                        let mut vals = Vec::with_capacity(layout.slots.len());
                        vals.push(builder.ins().iconst(layout.slots[0], i64::from(*tag)));
                        vals.push(vec_h);
                        while vals.len() < layout.slots.len() {
                            vals.push(builder.ins().iconst(types::I64, 0));
                        }
                        return Ok(Some((*dest, vals)));
                    }
                }
            }
            let mut raw = Vec::with_capacity(layout.slots.len());
            encode_value(shape, value, &mut raw).ok_or("failed to encode const value")?;
            let vals = raw
                .into_iter()
                .zip(layout.slots.iter().copied())
                .map(|(bits, ty)| {
                    let c = builder.ins().iconst(types::I64, bits as i64);
                    unpack_slot_from_i64(builder, c, ty)
                })
                .collect();
            Ok(Some((*dest, vals)))
        }
        Op::Clone { dest, source } => {
            let shape = &func.kinds[source.0];
            let cloned = lower_clone_value(
                builder,
                shape,
                &regs[source.0],
                ctx_ptr,
                fault_block,
                helpers,
                clone_shapes,
            )?;
            Ok(Some((*dest, cloned)))
        }
        Op::TextClone { dest, source } => {
            let h = emit_text_clone_fast(builder, ctx_ptr, regs[source.0][0], fault_block, helpers);
            Ok(Some((*dest, vec![h])))
        }
        Op::TextConcat { dest, left, right } => {
            let inline = builder
                .ins()
                .iconst(types::I8, i64::from(func.kinds[dest.0] == ValueShape::Text));
            let m_flag = builder.ins().iconst(types::I8, i64::from(moved));
            let call = helpers.call_text_concat(builder,
                &[ctx_ptr, regs[left.0][0], regs[right.0][0], inline, m_flag],
            );
            let h = builder.inst_results(call)[0];
            check_ctx_fault(builder, ctx_ptr, fault_block);
            Ok(Some((*dest, vec![h])))
        }
        Op::TextSplice { dest, source, start, end, replacement } => {
            let s_signed = builder
                .ins()
                .iconst(types::I8, i64::from(shape_is_signed_int(&func.kinds[start.0])));
            let e_signed = builder
                .ins()
                .iconst(types::I8, i64::from(shape_is_signed_int(&func.kinds[end.0])));
            let call = helpers.call_text_splice(builder,
                &[
                    ctx_ptr,
                    regs[source.0][0],
                    regs[start.0][0],
                    s_signed,
                    regs[end.0][0],
                    e_signed,
                    regs[replacement.0][0],
                ],
            );
            let h = builder.inst_results(call)[0];
            check_ctx_fault(builder, ctx_ptr, fault_block);
            Ok(Some((*dest, vec![h])))
        }
        Op::TextTruncate { dest, source, length } => {
            let s_flag = builder
                .ins()
                .iconst(types::I8, i64::from(shape_is_signed_int(&func.kinds[length.0])));
            let call = helpers.call_text_truncate(builder,
                &[ctx_ptr, regs[source.0][0], regs[length.0][0], s_flag],
            );
            let h = builder.inst_results(call)[0];
            check_ctx_fault(builder, ctx_ptr, fault_block);
            Ok(Some((*dest, vec![h])))
        }
        Op::TextQuery { dest, source, needle, query } => {
            let qcode = match query {
                TextQuery::Contains => 0i64,
                TextQuery::StartsWith => 1,
                TextQuery::EndsWith => 2,
                TextQuery::Find => 3,
            };
            let qv = builder.ins().iconst(types::I8, qcode);
            let call = helpers.call_text_query(builder,
                &[ctx_ptr, regs[source.0][0], regs[needle.0][0], qv],
            );
            let res = builder.inst_results(call)[0];
            check_ctx_fault(builder, ctx_ptr, fault_block);
            if *query == TextQuery::Find {
                let at = builder.ins().load(types::I64, MemFlags::trusted(), ctx_ptr, OFF_WIDE_TMP);
                Ok(Some((*dest, vec![res, at])))
            } else {
                Ok(Some((*dest, vec![res])))
            }
        }
        Op::VecClone { dest, source } => {
            let shape = &func.kinds[source.0];
            if matches!(shape, ValueShape::Slice(_)) {
                return Ok(Some((*dest, regs[source.0].clone())));
            }
            if matches!(
                shape,
                ValueShape::Vector(elem) | ValueShape::Array(elem, _)
                    if !needs_deep_clone(elem)
            ) {
                let call = helpers.call_vec_clone(builder, &[ctx_ptr, regs[source.0][0]]);
                let h = builder.inst_results(call)[0];
                check_ctx_fault(builder, ctx_ptr, fault_block);
                Ok(Some((*dest, vec![h])))
            } else {
                let cloned = lower_deep_clone(
                    builder,
                    shape,
                    &regs[source.0],
                    ctx_ptr,
                    fault_block,
                    helpers,
                    clone_shapes,
                )?;
                Ok(Some((*dest, cloned)))
            }
        }
        Op::VecNew { dest, capacity } => {
            let vec_shape = &func.kinds[dest.0];
            let ValueShape::Vector(elem) = vec_shape else {
                return Err("VecNew dest is not Vector".into());
            };
            let elem_slots = i64::from(super::encode_vec_slots_arg(elem).ok_or("unsupported vec elem")?);
            let max_len = vec_shape
                .sequence_capacity()
                .map_err(|e| e.0)? as i64;
            let is_signed = i64::from(shape_is_signed_int(&func.kinds[capacity.0]));
            let elem_shape_id = if needs_deep_clone(elem) {
                intern_clone_shape(clone_shapes, elem)
            } else {
                u32::MAX
            };
            let slots_val = builder.ins().iconst(types::I32, elem_slots);
            let max_val = builder.ins().iconst(types::I64, max_len);
            let s_flag = builder.ins().iconst(types::I8, is_signed);
            let shape_val = builder.ins().iconst(types::I32, i64::from(elem_shape_id));
            let call = helpers.call_vec_new(builder,
                &[ctx_ptr, slots_val, max_val, regs[capacity.0][0], s_flag, shape_val],
            );
            let h = builder.inst_results(call)[0];
            check_ctx_fault(builder, ctx_ptr, fault_block);
            Ok(Some((*dest, vec![h])))
        }
        Op::VecPush { dest, source, value } => {
            let elem_layout = ShapeLayout::of(&func.kinds[value.0]).ok_or("unsupported vec elem")?;
            let n_slots = elem_layout.slots.len();
            if moved && n_slots >= 1 {
                let h = regs[source.0][0];
                let ptr_ty = builder.func.dfg.value_type(ctx_ptr);
                let hdrs = builder.ins().load(ptr_ty, MemFlags::trusted(), ctx_ptr, OFF_VEC_HEADERS_PTR);
                let hdr_off = builder.ins().ishl_imm(h, 4);
                let hdr = builder.ins().iadd(hdrs, hdr_off);
                let len = builder.ins().uload32(MemFlags::trusted(), hdr, 8);
                let cap = builder.ins().uload32(MemFlags::trusted(), hdr, 12);
                let has_cap = builder.ins().icmp(IntCC::UnsignedLessThan, len, cap);
                let fast_blk = builder.create_block();
                let slow_blk = builder.create_block();
                builder.set_cold_block(slow_blk);
                let done_blk = builder.create_block();
                builder.ins().brif(has_cap, fast_blk, &[], slow_blk, &[]);
                builder.switch_to_block(fast_blk);
                let data_ptr = builder.ins().load(ptr_ty, MemFlags::trusted(), hdr, 0);
                if let Some((stride, _)) = super::packed_stride_info(&func.kinds[value.0]) {
                    let shift = stride.trailing_zeros() as i64;
                    let elem_off = if shift == 0 { len } else { builder.ins().ishl_imm(len, shift) };
                    let dst = builder.ins().iadd(data_ptr, elem_off);
                    store_packed_scalar(builder, stride, regs[value.0][0], elem_layout.slots[0], dst);
                } else {
                    let byte_stride = (n_slots as i64) * 8;
                    let elem_off = if (byte_stride as u64).is_power_of_two() {
                        builder.ins().ishl_imm(len, (byte_stride as u64).trailing_zeros() as i64)
                    } else {
                        builder.ins().imul_imm(len, byte_stride)
                    };
                    let dst = builder.ins().iadd(data_ptr, elem_off);
                    for (i, (&val, &ty)) in regs[value.0].iter().zip(elem_layout.slots.iter()).enumerate() {
                        let packed = pack_slot_to_i64(builder, val, ty);
                        builder.ins().store(MemFlags::trusted(), packed, dst, (i as i32) * 8);
                    }
                }
                let next_len = builder.ins().iadd_imm(len, 1);
                builder.ins().istore32(MemFlags::trusted(), next_len, hdr, 8);
                let dirty1 = builder.ins().iconst(types::I8, 1);
                builder.ins().store(MemFlags::trusted(), dirty1, ctx_ptr, OFF_VECS_LEN_DIRTY);
                builder.ins().jump(done_blk, &[]);
                builder.switch_to_block(slow_blk);
                let m_flag = builder.ins().iconst(types::I8, 1);
                if n_slots == 1 {
                    let packed = pack_slot_to_i64(builder, regs[value.0][0], elem_layout.slots[0]);
                    helpers.call_vec_push1(builder, &[ctx_ptr, h, packed, m_flag]);
                } else if n_slots == 2 {
                    let pv0 = pack_slot_to_i64(builder, regs[value.0][0], elem_layout.slots[0]);
                    let pv1 = pack_slot_to_i64(builder, regs[value.0][1], elem_layout.slots[1]);
                    helpers.call_vec_push2(builder, &[ctx_ptr, h, pv0, pv1, m_flag]);
                } else {
                    store_slots(builder, ctx_ptr, OFF_VEC_TMP, &regs[value.0], &elem_layout.slots);
                    helpers.call_vec_push_tmp(builder, &[ctx_ptr, h, m_flag]);
                }
                check_ctx_fault(builder, ctx_ptr, fault_block);
                builder.ins().jump(done_blk, &[]);
                builder.switch_to_block(done_blk);
                return Ok(Some((*dest, vec![h])));
            }
            let m_flag = builder.ins().iconst(types::I8, i64::from(moved));
            let call = if n_slots == 1 {
                let packed = pack_slot_to_i64(builder, regs[value.0][0], elem_layout.slots[0]);
                helpers.call_vec_push1(builder, &[ctx_ptr, regs[source.0][0], packed, m_flag])
            } else if n_slots == 2 {
                let pv0 = pack_slot_to_i64(builder, regs[value.0][0], elem_layout.slots[0]);
                let pv1 = pack_slot_to_i64(builder, regs[value.0][1], elem_layout.slots[1]);
                helpers.call_vec_push2(builder, &[ctx_ptr, regs[source.0][0], pv0, pv1, m_flag])
            } else {
                store_slots(builder, ctx_ptr, OFF_VEC_TMP, &regs[value.0], &elem_layout.slots);
                helpers.call_vec_push_tmp(builder, &[ctx_ptr, regs[source.0][0], m_flag])
            };
            let h = if moved { regs[source.0][0] } else { builder.inst_results(call)[0] };
            check_ctx_fault(builder, ctx_ptr, fault_block);
            Ok(Some((*dest, vec![h])))
        }
        Op::VecInsert { dest, source, index, value } => {
            let elem_layout = ShapeLayout::of(&func.kinds[value.0]).ok_or("unsupported vec elem")?;
            let n_slots = elem_layout.slots.len();
            let is_signed = i64::from(shape_is_signed_int(&func.kinds[index.0]));
            if moved && n_slots >= 1 && super::packed_stride_info(&func.kinds[value.0]).is_none() {
                let h = regs[source.0][0];
                let pos = regs[index.0][0];
                let ptr_ty = builder.func.dfg.value_type(ctx_ptr);
                let hdrs = builder.ins().load(ptr_ty, MemFlags::trusted(), ctx_ptr, OFF_VEC_HEADERS_PTR);
                let hdr_off = builder.ins().ishl_imm(h, 4);
                let hdr = builder.ins().iadd(hdrs, hdr_off);
                let len = builder.ins().uload32(MemFlags::trusted(), hdr, 8);
                let cap = builder.ins().uload32(MemFlags::trusted(), hdr, 12);
                let has_cap = builder.ins().icmp(IntCC::UnsignedLessThan, len, cap);
                // Unsigned <= also rejects negative i64 indices because len <= u32::MAX < 2^63.
                let pos_ok = builder.ins().icmp(IntCC::UnsignedLessThanOrEqual, pos, len);
                let can_fast = builder.ins().band(has_cap, pos_ok);
                let fast_blk = builder.create_block();
                let shift_blk = builder.create_block();
                builder.append_block_param(shift_blk, ptr_ty);
                let store_blk = builder.create_block();
                let slow_blk = builder.create_block();
                builder.set_cold_block(slow_blk);
                let done_blk = builder.create_block();
                builder.ins().brif(can_fast, fast_blk, &[], slow_blk, &[]);

                builder.switch_to_block(fast_blk);
                let data_ptr = builder.ins().load(ptr_ty, MemFlags::trusted(), hdr, 0);
                let byte_stride = (n_slots as i64) * 8;
                let (pos_off, len_off) = if (byte_stride as u64).is_power_of_two() {
                    let shift = (byte_stride as u64).trailing_zeros() as i64;
                    (builder.ins().ishl_imm(pos, shift), builder.ins().ishl_imm(len, shift))
                } else {
                    (builder.ins().imul_imm(pos, byte_stride), builder.ins().imul_imm(len, byte_stride))
                };
                let pos_ptr = builder.ins().iadd(data_ptr, pos_off);
                let end_ptr = builder.ins().iadd(data_ptr, len_off);
                let need_shift = builder.ins().icmp(IntCC::UnsignedGreaterThan, end_ptr, pos_ptr);
                builder.ins().brif(need_shift, shift_blk, &[end_ptr], store_blk, &[]);

                builder.switch_to_block(shift_blk);
                let cur_ptr = builder.block_params(shift_blk)[0];
                let prev_ptr = builder.ins().iadd_imm(cur_ptr, -byte_stride);
                for i in 0..n_slots {
                    let word = builder.ins().load(types::I64, MemFlags::trusted(), prev_ptr, (i as i32) * 8);
                    builder.ins().store(MemFlags::trusted(), word, cur_ptr, (i as i32) * 8);
                }
                let more = builder.ins().icmp(IntCC::UnsignedGreaterThan, prev_ptr, pos_ptr);
                builder.ins().brif(more, shift_blk, &[prev_ptr], store_blk, &[]);

                builder.switch_to_block(store_blk);
                for (i, (&val, &ty)) in regs[value.0].iter().zip(elem_layout.slots.iter()).enumerate() {
                    let packed = pack_slot_to_i64(builder, val, ty);
                    builder.ins().store(MemFlags::trusted(), packed, pos_ptr, (i as i32) * 8);
                }
                let next_len = builder.ins().iadd_imm(len, 1);
                builder.ins().istore32(MemFlags::trusted(), next_len, hdr, 8);
                let dirty1 = builder.ins().iconst(types::I8, 1);
                builder.ins().store(MemFlags::trusted(), dirty1, ctx_ptr, OFF_VECS_LEN_DIRTY);
                builder.ins().jump(done_blk, &[]);

                builder.switch_to_block(slow_blk);
                let s_flag = builder.ins().iconst(types::I8, is_signed);
                let m_flag = builder.ins().iconst(types::I8, 1);
                if n_slots == 1 {
                    let packed = pack_slot_to_i64(builder, regs[value.0][0], elem_layout.slots[0]);
                    helpers.call_vec_insert1(builder, &[ctx_ptr, h, pos, s_flag, packed, m_flag]);
                } else {
                    store_slots(builder, ctx_ptr, OFF_VEC_TMP, &regs[value.0], &elem_layout.slots);
                    helpers.call_vec_insert_tmp(builder, &[ctx_ptr, h, pos, s_flag, m_flag]);
                }
                check_ctx_fault(builder, ctx_ptr, fault_block);
                builder.ins().jump(done_blk, &[]);

                builder.switch_to_block(done_blk);
                return Ok(Some((*dest, vec![h])));
            }
            let s_flag = builder.ins().iconst(types::I8, is_signed);
            let m_flag = builder.ins().iconst(types::I8, i64::from(moved));
            let call = if n_slots == 1 {
                let packed = pack_slot_to_i64(builder, regs[value.0][0], elem_layout.slots[0]);
                helpers.call_vec_insert1(builder,
                    &[ctx_ptr, regs[source.0][0], regs[index.0][0], s_flag, packed, m_flag],
                )
            } else {
                store_slots(builder, ctx_ptr, OFF_VEC_TMP, &regs[value.0], &elem_layout.slots);
                helpers.call_vec_insert_tmp(builder,
                    &[ctx_ptr, regs[source.0][0], regs[index.0][0], s_flag, m_flag],
                )
            };
            let h = if moved { regs[source.0][0] } else { builder.inst_results(call)[0] };
            check_ctx_fault(builder, ctx_ptr, fault_block);
            Ok(Some((*dest, vec![h])))
        }
        Op::WithIndex { dest, source, index, value } => {
            let elem_layout = ShapeLayout::of(&func.kinds[value.0]).ok_or("unsupported vec elem")?;
            let nslots = elem_layout.slots.len();
            if let ValueShape::Slice(slice_elem) = &func.kinds[source.0] {
                let w0 = regs[source.0][0];
                let w1 = regs[source.0][1];
                let idx = regs[index.0][0];
                let slen = builder.ins().band_imm(w1, 0xFFFF_FFFF);
                // P0-1 x P0-4 guardrail: check 0 <= idx < slen BEFORE any vec_headers[w0] access!
                // In unsigned u64 comparison, negative i64 values have bit 63 == 1 (>= 2^63 > u32::MAX >= slen),
                // and slen == 0 traps on every index without dereferencing vec_headers[u64::MAX].
                let oob = builder.ins().icmp(IntCC::UnsignedGreaterThanOrEqual, idx, slen);
                trap_if(builder, oob, fault_block, FAULT_BOUNDS);

                let slots_arg = i64::from(super::encode_vec_slots_arg(slice_elem).ok_or("unsupported slice elem")?);
                let slots_val = builder.ins().iconst(types::I32, slots_arg);
                let max_val = builder.ins().iconst(types::I64, i64::from(u32::MAX));
                let shape_id = element_clone_id(builder, &func.kinds[source.0], clone_shapes)?;
                let is_signed = i64::from(shape_is_signed_int(&func.kinds[index.0]));

                if moved {
                    let start = builder.ins().ushr_imm(w1, 32);
                    let start_zero = builder.ins().icmp_imm(IntCC::Equal, start, 0);
                    let hdr = sequence_header(builder, ctx_ptr, w0, OFF_VEC_HEADERS_PTR);
                    let fast_cap = builder.ins().uload32(MemFlags::trusted(), hdr, 12);
                    let cap_ok = builder.ins().icmp_imm(IntCC::NotEqual, fast_cap, 0);
                    let can_inplace = builder.ins().band(start_zero, cap_ok);

                    let fast_blk = builder.create_block();
                    let slow_blk = builder.create_block();
                    builder.set_cold_block(slow_blk);
                    let done_blk = builder.create_block();
                    builder.append_block_param(done_blk, types::I64);
                    builder.append_block_param(done_blk, types::I64);
                    builder.ins().brif(can_inplace, fast_blk, &[], slow_blk, &[]);

                    builder.switch_to_block(fast_blk);
                    builder.seal_block(fast_blk);
                    let ptr_ty = builder.func.dfg.value_type(ctx_ptr);
                    let data_ptr = builder.ins().load(ptr_ty, MemFlags::trusted(), hdr, 0);
                    if let Some((stride, _)) = super::packed_stride_info(slice_elem) {
                        let shift = stride.trailing_zeros() as i64;
                        let elem_off = if shift == 0 { idx } else { builder.ins().ishl_imm(idx, shift) };
                        let elem_addr = builder.ins().iadd(data_ptr, elem_off);
                        store_packed_scalar(builder, stride, regs[value.0][0], elem_layout.slots[0], elem_addr);
                    } else {
                        let byte_stride = (nslots as i64) * 8;
                        let elem_off = if (byte_stride as u64).is_power_of_two() {
                            builder.ins().ishl_imm(idx, (byte_stride as u64).trailing_zeros() as i64)
                        } else {
                            builder.ins().imul_imm(idx, byte_stride)
                        };
                        let elem_addr = builder.ins().iadd(data_ptr, elem_off);
                        for (i, (&val, &ty)) in regs[value.0].iter().zip(elem_layout.slots.iter()).enumerate() {
                            let packed = pack_slot_to_i64(builder, val, ty);
                            builder.ins().store(MemFlags::trusted(), packed, elem_addr, (i as i32) * 8);
                        }
                    }
                    builder.ins().jump(done_blk, &[w0, slen]);

                    builder.switch_to_block(slow_blk);
                    builder.seal_block(slow_blk);
                    let vcall = helpers.call_vec_from_slice(
                        builder,
                        &[ctx_ptr, w0, w1, max_val, slots_val, shape_id],
                    );
                    let new_h = builder.inst_results(vcall)[0];
                    check_ctx_fault(builder, ctx_ptr, fault_block);
                    let s_flag = builder.ins().iconst(types::I8, is_signed);
                    let m_flag = builder.ins().iconst(types::I8, 1);
                    if nslots == 1 {
                        let packed = pack_slot_to_i64(builder, regs[value.0][0], elem_layout.slots[0]);
                        helpers.call_vec_set1(builder, &[ctx_ptr, new_h, idx, s_flag, packed, m_flag]);
                    } else {
                        store_slots(builder, ctx_ptr, OFF_VEC_TMP, &regs[value.0], &elem_layout.slots);
                        helpers.call_vec_set_tmp(builder, &[ctx_ptr, new_h, idx, s_flag, m_flag]);
                    }
                    check_ctx_fault(builder, ctx_ptr, fault_block);
                    builder.ins().jump(done_blk, &[new_h, slen]);

                    builder.switch_to_block(done_blk);
                    builder.seal_block(done_blk);
                    let out_w0 = builder.block_params(done_blk)[0];
                    let out_w1 = builder.block_params(done_blk)[1];
                    return Ok(Some((*dest, vec![out_w0, out_w1])));
                }

                let vcall = helpers.call_vec_from_slice(
                    builder,
                    &[ctx_ptr, w0, w1, max_val, slots_val, shape_id],
                );
                let new_h = builder.inst_results(vcall)[0];
                check_ctx_fault(builder, ctx_ptr, fault_block);
                let s_flag = builder.ins().iconst(types::I8, is_signed);
                let m_flag = builder.ins().iconst(types::I8, 1);
                if nslots == 1 {
                    let packed = pack_slot_to_i64(builder, regs[value.0][0], elem_layout.slots[0]);
                    helpers.call_vec_set1(builder, &[ctx_ptr, new_h, idx, s_flag, packed, m_flag]);
                } else {
                    store_slots(builder, ctx_ptr, OFF_VEC_TMP, &regs[value.0], &elem_layout.slots);
                    helpers.call_vec_set_tmp(builder, &[ctx_ptr, new_h, idx, s_flag, m_flag]);
                }
                check_ctx_fault(builder, ctx_ptr, fault_block);
                return Ok(Some((*dest, vec![new_h, slen])));
            }
            if let ValueShape::Array(arr_elem, arr_len) = &func.kinds[source.0] {
                if super::is_inline_array(arr_elem, *arr_len) {
                    let idx = regs[index.0][0];
                    if !index_read.guarded {
                        let oob = builder.ins().icmp_imm(IntCC::UnsignedGreaterThanOrEqual, idx, *arr_len as i64);
                        trap_if(builder, oob, fault_block, FAULT_BOUNDS);
                    }
                    let base_vals = if !moved && needs_deep_clone(arr_elem) {
                        lower_clone_value(
                            builder,
                            &func.kinds[source.0],
                            &regs[source.0],
                            ctx_ptr,
                            fault_block,
                            helpers,
                            clone_shapes,
                        )?
                    } else {
                        regs[source.0].clone()
                    };
                    if let Some(c) = const_ints[index.0] {
                        let ci = c as usize;
                        if ci < *arr_len {
                            let mut out = base_vals;
                            out[ci * nslots..(ci + 1) * nslots].copy_from_slice(&regs[value.0]);
                            return Ok(Some((*dest, out)));
                        }
                    }
                    let total_slots = *arr_len * nslots;
                    let ss = builder.create_sized_stack_slot(StackSlotData::new(
                        StackSlotKind::ExplicitSlot,
                        (total_slots * 8) as u32,
                        3,
                    ));
                    for i in 0..*arr_len {
                        for (j, &ty) in elem_layout.slots.iter().enumerate() {
                            let w = pack_slot_to_i64(builder, base_vals[i * nslots + j], ty);
                            builder.ins().stack_store(w, ss, ((i * nslots + j) * 8) as i32);
                        }
                    }
                    let ptr_ty = builder.func.dfg.value_type(ctx_ptr);
                    let base_addr = builder.ins().stack_addr(ptr_ty, ss, 0);
                    let byte_stride = (nslots as i64) * 8;
                    let elem_off = if (byte_stride as u64).is_power_of_two() {
                        builder.ins().ishl_imm(idx, (byte_stride as u64).trailing_zeros() as i64)
                    } else {
                        builder.ins().imul_imm(idx, byte_stride)
                    };
                    let elem_addr = builder.ins().iadd(base_addr, elem_off);
                    for (j, (&v, &ty)) in regs[value.0].iter().zip(elem_layout.slots.iter()).enumerate() {
                        let w = pack_slot_to_i64(builder, v, ty);
                        builder.ins().store(MemFlags::trusted(), w, elem_addr, (j * 8) as i32);
                    }
                    let mut out = Vec::with_capacity(total_slots);
                    for i in 0..*arr_len {
                        for (j, &ty) in elem_layout.slots.iter().enumerate() {
                            let raw = builder.ins().stack_load(types::I64, ss, ((i * nslots + j) * 8) as i32);
                            out.push(unpack_slot_from_i64(builder, raw, ty));
                        }
                    }
                    return Ok(Some((*dest, out)));
                }
            }
            if nslots >= 1 && moved {
                // Inline fast path for exclusive Owned Vec/Array element store (including multi-slot structs).
                // Shared slice views report fast_cap == 0 and route through the CoW runtime helper first.
                let h = regs[source.0][0];
                let ptr_ty = builder.func.dfg.value_type(ctx_ptr);
                let hdrs = builder.ins().load(ptr_ty, MemFlags::trusted(), ctx_ptr, OFF_VEC_HEADERS_PTR);
                let hdr_off = builder.ins().ishl_imm(h, 4);
                let hdr = builder.ins().iadd(hdrs, hdr_off);
                let fast_cap = builder.ins().uload32(MemFlags::trusted(), hdr, 12);
                let fast_blk = builder.create_block();
                let slow_blk = builder.create_block();
                builder.set_cold_block(slow_blk);
                let done_blk = builder.create_block();
                builder.ins().brif(fast_cap, fast_blk, &[], slow_blk, &[]);

                builder.switch_to_block(fast_blk);
                builder.seal_block(fast_blk);
                let idx = regs[index.0][0];
                if !index_read.guarded {
                    let len = builder.ins().uload32(MemFlags::trusted(), hdr, 8);
                    let oob = builder.ins().icmp(IntCC::UnsignedGreaterThanOrEqual, idx, len);
                    trap_if(builder, oob, fault_block, FAULT_BOUNDS);
                }
                let data_ptr = builder.ins().load(ptr_ty, MemFlags::trusted(), hdr, 0);
                if let Some((stride, _)) = super::packed_stride_info(&func.kinds[value.0]) {
                    let shift = stride.trailing_zeros() as i64;
                    let elem_off = if shift == 0 { idx } else { builder.ins().ishl_imm(idx, shift) };
                    let elem_addr = builder.ins().iadd(data_ptr, elem_off);
                    store_packed_scalar(builder, stride, regs[value.0][0], elem_layout.slots[0], elem_addr);
                } else {
                    let byte_stride = (nslots as i64) * 8;
                    let elem_off = if (byte_stride as u64).is_power_of_two() {
                        builder.ins().ishl_imm(idx, (byte_stride as u64).trailing_zeros() as i64)
                    } else {
                        builder.ins().imul_imm(idx, byte_stride)
                    };
                    let elem_addr = builder.ins().iadd(data_ptr, elem_off);
                    let src_vals = &regs[value.0];
                    for (i, (&val, &ty)) in src_vals.iter().zip(elem_layout.slots.iter()).enumerate() {
                        if index_read.same_elem_base.is_some_and(|br| regs[br.0].get(i) == Some(&val)) {
                            continue;
                        }
                        let packed = pack_slot_to_i64(builder, val, ty);
                        builder.ins().store(MemFlags::trusted(), packed, elem_addr, (i as i32) * 8);
                    }
                }
                builder.ins().jump(done_blk, &[]);

                builder.switch_to_block(slow_blk);
                builder.seal_block(slow_blk);
                let is_signed = i64::from(shape_is_signed_int(&func.kinds[index.0]));
                let s_flag = builder.ins().iconst(types::I8, is_signed);
                let m_flag = builder.ins().iconst(types::I8, 1);
                if nslots == 1 {
                    let packed = pack_slot_to_i64(builder, regs[value.0][0], elem_layout.slots[0]);
                    helpers.call_vec_set1(builder, &[ctx_ptr, h, regs[index.0][0], s_flag, packed, m_flag]);
                } else {
                    store_slots(builder, ctx_ptr, OFF_VEC_TMP, &regs[value.0], &elem_layout.slots);
                    helpers.call_vec_set_tmp(builder, &[ctx_ptr, h, regs[index.0][0], s_flag, m_flag]);
                }
                check_ctx_fault(builder, ctx_ptr, fault_block);
                builder.ins().jump(done_blk, &[]);

                builder.switch_to_block(done_blk);
                builder.seal_block(done_blk);
                return Ok(Some((*dest, vec![h])));
            }
            let is_signed = i64::from(shape_is_signed_int(&func.kinds[index.0]));
            let s_flag = builder.ins().iconst(types::I8, is_signed);
            let m_flag = builder.ins().iconst(types::I8, i64::from(moved));
            let call = if elem_layout.slots.len() == 1 {
                let packed = pack_slot_to_i64(builder, regs[value.0][0], elem_layout.slots[0]);
                helpers.call_vec_set1(builder,
                    &[ctx_ptr, regs[source.0][0], regs[index.0][0], s_flag, packed, m_flag],
                )
            } else {
                store_slots(builder, ctx_ptr, OFF_VEC_TMP, &regs[value.0], &elem_layout.slots);
                helpers.call_vec_set_tmp(builder,
                    &[ctx_ptr, regs[source.0][0], regs[index.0][0], s_flag, m_flag],
                )
            };
            let h = if moved { regs[source.0][0] } else { builder.inst_results(call)[0] };
            check_ctx_fault(builder, ctx_ptr, fault_block);
            Ok(Some((*dest, vec![h])))
        }
        Op::Capacity { dest, source } => {
            if matches!(&func.kinds[source.0], ValueShape::Slice(_)) {
                let len = builder.ins().band_imm(regs[source.0][1], 0xFFFF_FFFF);
                return Ok(Some((*dest, vec![len])));
            }
            let call = helpers.call_vec_cap(builder, &[ctx_ptr, regs[source.0][0]]);
            Ok(Some((*dest, vec![builder.inst_results(call)[0]])))
        }
        Op::Array { dest, elements } => {
            let ValueShape::Array(elem, len) = &func.kinds[dest.0] else {
                return Err("Array dest is not Array".into());
            };
            let elem_layout = ShapeLayout::of(elem).ok_or("unsupported array elem")?;
            if super::is_inline_array(elem, *len) {
                if elements.len() != *len {
                    return Err("inline Array literal length mismatch".into());
                }
                let mut vals = Vec::with_capacity(*len * elem_layout.slots.len());
                for el in elements {
                    vals.extend_from_slice(&regs[el.0]);
                }
                return Ok(Some((*dest, vals)));
            }
            let elem_shape_id = if needs_deep_clone(elem) {
                intern_clone_shape(clone_shapes, elem)
            } else {
                u32::MAX
            };
            let encoded_slots = i64::from(super::encode_vec_slots_arg(elem).ok_or("unsupported array elem")?);
            let slots_val = builder.ins().iconst(types::I32, encoded_slots);
            let max_val = builder.ins().iconst(types::I64, (*len).max(elements.len()) as i64);
            let cap_val = builder.ins().iconst(types::I64, elements.len() as i64);
            let shape_val = builder.ins().iconst(types::I32, i64::from(elem_shape_id));
            if elements.len() >= 2 && elements.iter().all(|e| *e == elements[0]) {
                store_slots(builder, ctx_ptr, OFF_VEC_TMP, &regs[elements[0].0], &elem_layout.slots);
                let call = helpers.call_vec_new_splat(
                    builder,
                    &[ctx_ptr, slots_val, max_val, cap_val, shape_val],
                );
                let h = builder.inst_results(call)[0];
                check_ctx_fault(builder, ctx_ptr, fault_block);
                return Ok(Some((*dest, vec![h])));
            }
            let s_flag = builder.ins().iconst(types::I8, 0);
            let call = helpers.call_vec_new(builder, &[ctx_ptr, slots_val, max_val, cap_val, s_flag, shape_val]);
            let mut h = builder.inst_results(call)[0];
            check_ctx_fault(builder, ctx_ptr, fault_block);
            let m_flag = builder.ins().iconst(types::I8, 1);
            for el in elements {
                let pcall = if elem_layout.slots.len() == 1 {
                    let packed = pack_slot_to_i64(builder, regs[el.0][0], elem_layout.slots[0]);
                    helpers.call_vec_push1(builder, &[ctx_ptr, h, packed, m_flag])
                } else if elem_layout.slots.len() == 2 {
                    let pv0 = pack_slot_to_i64(builder, regs[el.0][0], elem_layout.slots[0]);
                    let pv1 = pack_slot_to_i64(builder, regs[el.0][1], elem_layout.slots[1]);
                    helpers.call_vec_push2(builder, &[ctx_ptr, h, pv0, pv1, m_flag])
                } else {
                    store_slots(builder, ctx_ptr, OFF_VEC_TMP, &regs[el.0], &elem_layout.slots);
                    helpers.call_vec_push_tmp(builder, &[ctx_ptr, h, m_flag])
                };
                h = builder.inst_results(pcall)[0];
                check_ctx_fault(builder, ctx_ptr, fault_block);
            }
            Ok(Some((*dest, vec![h])))
        }
        Op::Slice { dest, source, start, end } => {
            let s_signed = builder
                .ins()
                .iconst(types::I8, i64::from(shape_is_signed_int(&func.kinds[start.0])));
            let e_signed = builder
                .ins()
                .iconst(types::I8, i64::from(shape_is_signed_int(&func.kinds[end.0])));
            if matches!(&func.kinds[dest.0], ValueShape::Slice(_)) {
                let s_val = regs[start.0][0];
                let e_val = regs[end.0][0];
                match &func.kinds[source.0] {
                    ValueShape::Slice(_) => {
                        let w0 = regs[source.0][0];
                        let w1 = regs[source.0][1];
                        let old_len = builder.ins().band_imm(w1, 0xFFFF_FFFF);
                        let bad_order = builder.ins().icmp(IntCC::UnsignedGreaterThan, s_val, e_val);
                        let bad_end = builder.ins().icmp(IntCC::UnsignedGreaterThan, e_val, old_len);
                        let bad = builder.ins().bor(bad_order, bad_end);
                        trap_if(builder, bad, fault_block, FAULT_BOUNDS);
                        let new_len = builder.ins().isub(e_val, s_val);
                        let old_start = builder.ins().ushr_imm(w1, 32);
                        let new_start = builder.ins().iadd(old_start, s_val);
                        let start_hi = builder.ins().ishl_imm(new_start, 32);
                        let new_w1_ne = builder.ins().bor(start_hi, new_len);
                        let is_empty = builder.ins().icmp_imm(IntCC::Equal, new_len, 0);
                        let neg1 = builder.ins().iconst(types::I64, -1);
                        let zero = builder.ins().iconst(types::I64, 0);
                        let out_w0 = builder.ins().select(is_empty, neg1, w0);
                        let out_w1 = builder.ins().select(is_empty, zero, new_w1_ne);
                        return Ok(Some((*dest, vec![out_w0, out_w1])));
                    }
                    ValueShape::Array(elem, len) if super::is_inline_array(elem, *len) => {
                        let bad_order = builder.ins().icmp(IntCC::UnsignedGreaterThan, s_val, e_val);
                        let bad_end = builder.ins().icmp_imm(IntCC::UnsignedGreaterThan, e_val, *len as i64);
                        let bad = builder.ins().bor(bad_order, bad_end);
                        trap_if(builder, bad, fault_block, FAULT_BOUNDS);
                        let new_len = builder.ins().isub(e_val, s_val);
                        let non_empty_blk = builder.create_block();
                        let join_blk = builder.create_block();
                        builder.append_block_param(join_blk, types::I64);
                        builder.append_block_param(join_blk, types::I64);
                        let neg1 = builder.ins().iconst(types::I64, -1);
                        let zero = builder.ins().iconst(types::I64, 0);
                        builder.ins().brif(new_len, non_empty_blk, &[], join_blk, &[neg1, zero]);

                        builder.switch_to_block(non_empty_blk);
                        builder.seal_block(non_empty_blk);
                        let arr_layout = ShapeLayout::of(&func.kinds[source.0]).ok_or("unsupported inline array")?;
                        store_slots(builder, ctx_ptr, OFF_VEC_TMP, &regs[source.0], &arr_layout.slots);
                        let slots_arg = i64::from(super::encode_vec_slots_arg(elem).ok_or("unsupported array elem")?);
                        let slots_val = builder.ins().iconst(types::I32, slots_arg);
                        let len_val = builder.ins().iconst(types::I64, *len as i64);
                        let shape_id = element_clone_id(builder, &func.kinds[source.0], clone_shapes)?;
                        let m_flag = builder.ins().iconst(types::I8, i64::from(moved));
                        let tmp_call = helpers.call_vec_from_inline_tmp(
                            builder,
                            &[ctx_ptr, slots_val, len_val, len_val, shape_id, m_flag],
                        );
                        let tmp_h = builder.inst_results(tmp_call)[0];
                        check_ctx_fault(builder, ctx_ptr, fault_block);
                        let one8 = builder.ins().iconst(types::I8, 1);
                        let scall = helpers.call_slice_from_vec(
                            builder,
                            &[ctx_ptr, tmp_h, s_val, s_signed, e_val, e_signed, shape_id, one8],
                        );
                        let sw0 = builder.inst_results(scall)[0];
                        check_ctx_fault(builder, ctx_ptr, fault_block);
                        let sw1 = builder.ins().load(types::I64, MemFlags::trusted(), ctx_ptr, OFF_WIDE_TMP);
                        builder.ins().jump(join_blk, &[sw0, sw1]);

                        builder.switch_to_block(join_blk);
                        builder.seal_block(join_blk);
                        let params = builder.block_params(join_blk).to_vec();
                        return Ok(Some((*dest, params)));
                    }
                    shape @ (ValueShape::Vector(_) | ValueShape::Array(_, _)) => {
                        let shape_id = element_clone_id(builder, shape, clone_shapes)?;
                        let m_flag = builder.ins().iconst(types::I8, i64::from(moved));
                        let call = helpers.call_slice_from_vec(
                            builder,
                            &[ctx_ptr, regs[source.0][0], s_val, s_signed, e_val, e_signed, shape_id, m_flag],
                        );
                        let w0 = builder.inst_results(call)[0];
                        check_ctx_fault(builder, ctx_ptr, fault_block);
                        let w1 = builder.ins().load(types::I64, MemFlags::trusted(), ctx_ptr, OFF_WIDE_TMP);
                        return Ok(Some((*dest, vec![w0, w1])));
                    }
                    other => return Err(format!("unsupported Slice-dest source shape {other:?}")),
                }
            }
            let args = [ctx_ptr, regs[source.0][0], regs[start.0][0], s_signed, regs[end.0][0], e_signed];
            let call = match &func.kinds[source.0] {
                ValueShape::Binary => {
                    if moved
                        && !shape_is_signed_int(&func.kinds[start.0])
                        && !shape_is_signed_int(&func.kinds[end.0])
                    {
                        helpers.call_binary_slice_u64_moved(builder,
                            &[ctx_ptr, regs[source.0][0], regs[start.0][0], regs[end.0][0]],
                        )
                    } else {
                        let m_flag = builder.ins().iconst(types::I8, i64::from(moved));
                        let bargs = [args[0], args[1], args[2], args[3], args[4], args[5], m_flag];
                        helpers.call_binary_slice(builder, &bargs)
                    }
                }
                ValueShape::Array(elem, len) if super::is_inline_array(elem, *len) => {
                    let arr_layout = ShapeLayout::of(&func.kinds[source.0]).ok_or("unsupported inline array")?;
                    store_slots(builder, ctx_ptr, OFF_VEC_TMP, &regs[source.0], &arr_layout.slots);
                    let slots_arg = i64::from(super::encode_vec_slots_arg(elem).ok_or("unsupported array elem")?);
                    let slots_val = builder.ins().iconst(types::I32, slots_arg);
                    let len_val = builder.ins().iconst(types::I64, *len as i64);
                    let shape_id = element_clone_id(builder, &func.kinds[source.0], clone_shapes)?;
                    let m_flag = builder.ins().iconst(types::I8, i64::from(moved));
                    let tmp_call = helpers.call_vec_from_inline_tmp(
                        builder,
                        &[ctx_ptr, slots_val, len_val, len_val, shape_id, m_flag],
                    );
                    let tmp_h = builder.inst_results(tmp_call)[0];
                    check_ctx_fault(builder, ctx_ptr, fault_block);
                    helpers.call_vec_slice(
                        builder,
                        &[ctx_ptr, tmp_h, regs[start.0][0], s_signed, regs[end.0][0], e_signed, shape_id],
                    )
                }
                shape @ (ValueShape::Vector(_) | ValueShape::Array(_, _)) => {
                    let shape_id = element_clone_id(builder, shape, clone_shapes)?;
                    let mut args = args.to_vec();
                    args.push(shape_id);
                    helpers.call_vec_slice(builder, &args)
                }
                ValueShape::Text | ValueShape::HeapText => helpers.call_text_slice(builder, &args),
                other => return Err(format!("unsupported Slice shape {other:?}")),
            };
            let h = builder.inst_results(call)[0];
            check_ctx_fault(builder, ctx_ptr, fault_block);
            Ok(Some((*dest, vec![h])))
        }
        Op::VecFrom { dest, source } => {
            let max_len = func.kinds[dest.0].sequence_capacity().map_err(|e| e.0)? as i64;
            let max_val = builder.ins().iconst(types::I64, max_len);
            let shape_id = element_clone_id(builder, &func.kinds[source.0], clone_shapes)?;
            if let ValueShape::Slice(elem) = &func.kinds[source.0] {
                let slots_arg = i64::from(super::encode_vec_slots_arg(elem).ok_or("unsupported slice elem")?);
                let slots_val = builder.ins().iconst(types::I32, slots_arg);
                let call = helpers.call_vec_from_slice(
                    builder,
                    &[ctx_ptr, regs[source.0][0], regs[source.0][1], max_val, slots_val, shape_id],
                );
                let h = builder.inst_results(call)[0];
                check_ctx_fault(builder, ctx_ptr, fault_block);
                return Ok(Some((*dest, vec![h])));
            }
            if let ValueShape::Array(elem, len) = &func.kinds[source.0] {
                if super::is_inline_array(elem, *len) {
                    let arr_layout = ShapeLayout::of(&func.kinds[source.0]).ok_or("unsupported inline array")?;
                    store_slots(builder, ctx_ptr, OFF_VEC_TMP, &regs[source.0], &arr_layout.slots);
                    let slots_arg = i64::from(super::encode_vec_slots_arg(elem).ok_or("unsupported array elem")?);
                    let slots_val = builder.ins().iconst(types::I32, slots_arg);
                    let len_val = builder.ins().iconst(types::I64, *len as i64);
                    let m_flag = builder.ins().iconst(types::I8, i64::from(moved));
                    let call = helpers.call_vec_from_inline_tmp(
                        builder,
                        &[ctx_ptr, slots_val, len_val, max_val, shape_id, m_flag],
                    );
                    let h = builder.inst_results(call)[0];
                    check_ctx_fault(builder, ctx_ptr, fault_block);
                    return Ok(Some((*dest, vec![h])));
                }
            }
            let call = helpers.call_vec_from(builder, &[ctx_ptr, regs[source.0][0], max_val, shape_id]);
            let h = builder.inst_results(call)[0];
            check_ctx_fault(builder, ctx_ptr, fault_block);
            Ok(Some((*dest, vec![h])))
        }
        Op::VecClear { dest, source } => {
            let m_flag = builder.ins().iconst(types::I8, i64::from(moved));
            let reset_capacity = builder.ins().iconst(types::I8, 0);
            let call = helpers.call_vec_clear(builder, &[ctx_ptr, regs[source.0][0], m_flag, reset_capacity]);
            let h = builder.inst_results(call)[0];
            check_ctx_fault(builder, ctx_ptr, fault_block);
            Ok(Some((*dest, vec![h])))
        }
        Op::VecReserve { dest, source, additional } => {
            let s_flag = builder
                .ins()
                .iconst(types::I8, i64::from(shape_is_signed_int(&func.kinds[additional.0])));
            let m_flag = builder.ins().iconst(types::I8, i64::from(moved));
            let call = helpers.call_vec_reserve(builder,
                &[ctx_ptr, regs[source.0][0], regs[additional.0][0], s_flag, m_flag],
            );
            let h = builder.inst_results(call)[0];
            check_ctx_fault(builder, ctx_ptr, fault_block);
            Ok(Some((*dest, vec![h])))
        }
        Op::VecExtend { dest, source, other } => {
            let m_flag = builder.ins().iconst(types::I8, i64::from(moved));
            let shape_id = element_clone_id(builder, &func.kinds[other.0], clone_shapes)?;
            if matches!(&func.kinds[other.0], ValueShape::Slice(_)) {
                let call = helpers.call_vec_extend_slice(
                    builder,
                    &[ctx_ptr, regs[source.0][0], regs[other.0][0], regs[other.0][1], m_flag, shape_id],
                );
                let h = builder.inst_results(call)[0];
                check_ctx_fault(builder, ctx_ptr, fault_block);
                return Ok(Some((*dest, vec![h])));
            }
            let call = helpers.call_vec_extend(builder,
                &[ctx_ptr, regs[source.0][0], regs[other.0][0], m_flag, shape_id],
            );
            let h = builder.inst_results(call)[0];
            check_ctx_fault(builder, ctx_ptr, fault_block);
            Ok(Some((*dest, vec![h])))
        }
        Op::VecTruncate { dest, source, length } => {
            let s_flag = builder
                .ins()
                .iconst(types::I8, i64::from(shape_is_signed_int(&func.kinds[length.0])));
            let m_flag = builder.ins().iconst(types::I8, i64::from(moved));
            let call = helpers.call_vec_truncate(builder,
                &[ctx_ptr, regs[source.0][0], regs[length.0][0], s_flag, m_flag],
            );
            let h = builder.inst_results(call)[0];
            check_ctx_fault(builder, ctx_ptr, fault_block);
            Ok(Some((*dest, vec![h])))
        }
        Op::VecReverse { dest, source } => {
            let m_flag = builder.ins().iconst(types::I8, i64::from(moved));
            let call = helpers.call_vec_reverse(builder, &[ctx_ptr, regs[source.0][0], m_flag]);
            let h = builder.inst_results(call)[0];
            check_ctx_fault(builder, ctx_ptr, fault_block);
            Ok(Some((*dest, vec![h])))
        }
        Op::VecSwap { dest, source, left, right } => {
            let ValueShape::Vector(elem) = &func.kinds[source.0] else {
                return Err("VecSwap source is not Vector".into());
            };
            let elem_layout = ShapeLayout::of(elem).ok_or("unsupported vec elem")?;
            let nslots = elem_layout.slots.len();
            if moved && nslots >= 1 {
                let h = regs[source.0][0];
                let li = regs[left.0][0];
                let ri = regs[right.0][0];
                let ptr_ty = builder.func.dfg.value_type(ctx_ptr);
                let hdrs = builder.ins().load(ptr_ty, MemFlags::trusted(), ctx_ptr, OFF_VEC_HEADERS_PTR);
                let hdr_off = builder.ins().ishl_imm(h, 4);
                let hdr = builder.ins().iadd(hdrs, hdr_off);
                let len = builder.ins().uload32(MemFlags::trusted(), hdr, 8);
                let fast_cap = builder.ins().uload32(MemFlags::trusted(), hdr, 12);
                let has_cap = builder.ins().icmp_imm(IntCC::NotEqual, fast_cap, 0);
                // Unsigned < rejects negative i64 indices too because len <= u32::MAX < 2^63.
                let l_ok = builder.ins().icmp(IntCC::UnsignedLessThan, li, len);
                let r_ok = builder.ins().icmp(IntCC::UnsignedLessThan, ri, len);
                let lr_ok = builder.ins().band(l_ok, r_ok);
                let can_fast = builder.ins().band(has_cap, lr_ok);

                let fast_blk = builder.create_block();
                let swap_blk = builder.create_block();
                let slow_blk = builder.create_block();
                builder.set_cold_block(slow_blk);
                let done_blk = builder.create_block();
                builder.ins().brif(can_fast, fast_blk, &[], slow_blk, &[]);

                builder.switch_to_block(fast_blk);
                builder.seal_block(fast_blk);
                let diff = builder.ins().icmp(IntCC::NotEqual, li, ri);
                builder.ins().brif(diff, swap_blk, &[], done_blk, &[]);

                builder.switch_to_block(swap_blk);
                builder.seal_block(swap_blk);
                let data_ptr = builder.ins().load(ptr_ty, MemFlags::trusted(), hdr, 0);
                if let Some((stride, _)) = super::packed_stride_info(elem) {
                    let shift = stride.trailing_zeros() as i64;
                    let loff = if shift == 0 { li } else { builder.ins().ishl_imm(li, shift) };
                    let roff = if shift == 0 { ri } else { builder.ins().ishl_imm(ri, shift) };
                    let la = builder.ins().iadd(data_ptr, loff);
                    let ra = builder.ins().iadd(data_ptr, roff);
                    match stride {
                        1 => {
                            let lv = builder.ins().uload8(types::I64, MemFlags::trusted(), la, 0);
                            let rv = builder.ins().uload8(types::I64, MemFlags::trusted(), ra, 0);
                            builder.ins().istore8(MemFlags::trusted(), rv, la, 0);
                            builder.ins().istore8(MemFlags::trusted(), lv, ra, 0);
                        }
                        2 => {
                            let lv = builder.ins().uload16(types::I64, MemFlags::trusted(), la, 0);
                            let rv = builder.ins().uload16(types::I64, MemFlags::trusted(), ra, 0);
                            builder.ins().istore16(MemFlags::trusted(), rv, la, 0);
                            builder.ins().istore16(MemFlags::trusted(), lv, ra, 0);
                        }
                        4 => {
                            let lv = builder.ins().uload32(MemFlags::trusted(), la, 0);
                            let rv = builder.ins().uload32(MemFlags::trusted(), ra, 0);
                            builder.ins().istore32(MemFlags::trusted(), rv, la, 0);
                            builder.ins().istore32(MemFlags::trusted(), lv, ra, 0);
                        }
                        _ => unreachable!(),
                    }
                } else {
                    let byte_stride = (nslots as i64) * 8;
                    let (loff, roff) = if (byte_stride as u64).is_power_of_two() {
                        let shift = (byte_stride as u64).trailing_zeros() as i64;
                        (builder.ins().ishl_imm(li, shift), builder.ins().ishl_imm(ri, shift))
                    } else {
                        (builder.ins().imul_imm(li, byte_stride), builder.ins().imul_imm(ri, byte_stride))
                    };
                    let la = builder.ins().iadd(data_ptr, loff);
                    let ra = builder.ins().iadd(data_ptr, roff);
                    for i in 0..nslots {
                        let off = (i as i32) * 8;
                        let lv = builder.ins().load(types::I64, MemFlags::trusted(), la, off);
                        let rv = builder.ins().load(types::I64, MemFlags::trusted(), ra, off);
                        builder.ins().store(MemFlags::trusted(), rv, la, off);
                        builder.ins().store(MemFlags::trusted(), lv, ra, off);
                    }
                }
                builder.ins().jump(done_blk, &[]);

                builder.switch_to_block(slow_blk);
                builder.seal_block(slow_blk);
                let l_signed = builder.ins().iconst(types::I8, i64::from(shape_is_signed_int(&func.kinds[left.0])));
                let r_signed = builder.ins().iconst(types::I8, i64::from(shape_is_signed_int(&func.kinds[right.0])));
                let m_flag = builder.ins().iconst(types::I8, 1);
                helpers.call_vec_swap(builder, &[ctx_ptr, h, li, l_signed, ri, r_signed, m_flag]);
                check_ctx_fault(builder, ctx_ptr, fault_block);
                builder.ins().jump(done_blk, &[]);

                builder.switch_to_block(done_blk);
                builder.seal_block(done_blk);
                return Ok(Some((*dest, vec![h])));
            }
            let l_signed = builder
                .ins()
                .iconst(types::I8, i64::from(shape_is_signed_int(&func.kinds[left.0])));
            let r_signed = builder
                .ins()
                .iconst(types::I8, i64::from(shape_is_signed_int(&func.kinds[right.0])));
            let m_flag = builder.ins().iconst(types::I8, i64::from(moved));
            let call = helpers.call_vec_swap(builder,
                &[ctx_ptr, regs[source.0][0], regs[left.0][0], l_signed, regs[right.0][0], r_signed, m_flag],
            );
            let h = builder.inst_results(call)[0];
            check_ctx_fault(builder, ctx_ptr, fault_block);
            Ok(Some((*dest, vec![h])))
        }
        Op::BinaryNew { dest } => {
            let call = helpers.call_binary_new(builder, &[ctx_ptr]);
            let handle = builder.inst_results(call)[0];
            check_ctx_fault(builder, ctx_ptr, fault_block);
            Ok(Some((*dest, vec![handle])))
        }
        Op::BinaryPush { dest, source, value } => {
            match &func.kinds[value.0] {
                ValueShape::Wide(w) => {
                    let s_flag = builder.ins().iconst(types::I8, i64::from(matches!(w, WideInt::I128)));
                    let m_flag = builder.ins().iconst(types::I8, i64::from(moved));
                    let call = helpers.call_binary_push_wide(
                        builder,
                        &[ctx_ptr, regs[source.0][0], regs[value.0][0], regs[value.0][1], s_flag, m_flag],
                    );
                    let h = builder.inst_results(call)[0];
                    check_ctx_fault(builder, ctx_ptr, fault_block);
                    return Ok(Some((*dest, vec![h])));
                }
                ValueShape::Float(fk) => {
                    let bits = match fk {
                        FloatKind::F32 => {
                            let b32 = builder.ins().bitcast(types::I32, MemFlags::new(), regs[value.0][0]);
                            builder.ins().uextend(types::I64, b32)
                        }
                        FloatKind::F64 => builder.ins().bitcast(types::I64, MemFlags::new(), regs[value.0][0]),
                    };
                    let w_flag = builder.ins().iconst(
                        types::I8,
                        if matches!(fk, FloatKind::F32) { 4 } else { 8 },
                    );
                    let m_flag = builder.ins().iconst(types::I8, i64::from(moved));
                    let call = helpers.call_binary_push_float(
                        builder,
                        &[ctx_ptr, regs[source.0][0], bits, w_flag, m_flag],
                    );
                    let h = builder.inst_results(call)[0];
                    check_ctx_fault(builder, ctx_ptr, fault_block);
                    return Ok(Some((*dest, vec![h])));
                }
                _ => {}
            }
            let is_signed = i64::from(
                shape_is_signed_int(&func.kinds[value.0])
                    || matches!(func.kinds[value.0], ValueShape::Narrow(k) if k.signed()),
            );
            if moved {
                let h = regs[source.0][0];
                let val = regs[value.0][0];
                let ptr_ty = builder.func.dfg.value_type(ctx_ptr);
                let byte_ok = builder.ins().icmp_imm(IntCC::UnsignedLessThanOrEqual, val, 255);
                let hdrs = builder.ins().load(ptr_ty, MemFlags::trusted(), ctx_ptr, OFF_BINARY_HEADERS_PTR);
                let hdr_off = builder.ins().ishl_imm(h, 4);
                let hdr = builder.ins().iadd(hdrs, hdr_off);
                let len = builder.ins().load(types::I64, MemFlags::trusted(), hdr, 8);
                let caps = builder.ins().load(ptr_ty, MemFlags::trusted(), ctx_ptr, OFF_BINARY_CAPS_PTR);
                let cap_off = builder.ins().ishl_imm(h, 3);
                let cap_addr = builder.ins().iadd(caps, cap_off);
                let cap = builder.ins().load(types::I64, MemFlags::trusted(), cap_addr, 0);
                let has_cap = builder.ins().icmp(IntCC::UnsignedLessThan, len, cap);
                let can_fast = builder.ins().band(byte_ok, has_cap);
                let fast_blk = builder.create_block();
                let slow_blk = builder.create_block();
                builder.set_cold_block(slow_blk);
                let done_blk = builder.create_block();
                builder.append_block_param(done_blk, types::I64);
                builder.ins().brif(can_fast, fast_blk, &[], slow_blk, &[]);

                builder.switch_to_block(fast_blk);
                let data_ptr = builder.ins().load(ptr_ty, MemFlags::trusted(), hdr, 0);
                let dst = builder.ins().iadd(data_ptr, len);
                builder.ins().istore8(MemFlags::trusted(), val, dst, 0);
                let next_len = builder.ins().iadd_imm(len, 1);
                builder.ins().store(MemFlags::trusted(), next_len, hdr, 8);
                let bdirty1 = builder.ins().iconst(types::I8, 1);
                builder.ins().store(MemFlags::trusted(), bdirty1, ctx_ptr, OFF_BINS_LEN_DIRTY);
                builder.ins().jump(done_blk, &[h]);

                builder.switch_to_block(slow_blk);
                let s_flag = builder.ins().iconst(types::I8, is_signed);
                let m_flag = builder.ins().iconst(types::I8, 1);
                let call = helpers.call_binary_push(builder, &[ctx_ptr, h, val, s_flag, m_flag]);
                let slow_h = builder.inst_results(call)[0];
                check_ctx_fault(builder, ctx_ptr, fault_block);
                builder.ins().jump(done_blk, &[slow_h]);

                builder.switch_to_block(done_blk);
                let out_h = builder.block_params(done_blk)[0];
                return Ok(Some((*dest, vec![out_h])));
            }
            let s_flag = builder.ins().iconst(types::I8, is_signed);
            let m_flag = builder.ins().iconst(types::I8, 0);
            let call = helpers.call_binary_push(builder,
                &[ctx_ptr, regs[source.0][0], regs[value.0][0], s_flag, m_flag],
            );
            let h = builder.inst_results(call)[0];
            check_ctx_fault(builder, ctx_ptr, fault_block);
            Ok(Some((*dest, vec![h])))
        }
        Op::BinaryConcat { dest, left, right } => {
            let m_flag = builder.ins().iconst(types::I8, i64::from(moved));
            let call = helpers.call_binary_concat(builder,
                &[ctx_ptr, regs[left.0][0], regs[right.0][0], m_flag],
            );
            let h = builder.inst_results(call)[0];
            check_ctx_fault(builder, ctx_ptr, fault_block);
            Ok(Some((*dest, vec![h])))
        }
        Op::MapNew { dest } => {
            let map_shape = &func.kinds[dest.0];
            let (k_shape, v_shape) = map_shape.map_parts().map_err(|e| e.0)?;
            let k_slots = ShapeLayout::of(k_shape).ok_or("unsupported map key")?.slots.len() as i64;
            let v_slots = ShapeLayout::of(v_shape).ok_or("unsupported map val")?.slots.len() as i64;
            let max_len = map_shape.sequence_capacity().unwrap_or_else(|_| celc_mir::sum_layout::max_container_items()) as i64;
            let val_shape_id = if needs_deep_clone(v_shape) {
                intern_clone_shape(clone_shapes, v_shape)
            } else {
                u32::MAX
            };
            let ks = builder.ins().iconst(types::I32, k_slots);
            let vs = builder.ins().iconst(types::I32, v_slots);
            let ml = builder.ins().iconst(types::I64, max_len);
            let vs_id = builder.ins().iconst(types::I32, i64::from(val_shape_id));
            let call = helpers.call_map_new(builder, &[ctx_ptr, ks, vs, ml, vs_id]);
            Ok(Some((*dest, vec![builder.inst_results(call)[0]])))
        }
        Op::MapPut { dest, source, key, value } => {
            let (k_shape, v_shape) = func.kinds[source.0].map_parts().map_err(|e| e.0)?;
            let k_layout = ShapeLayout::of(k_shape).ok_or("unsupported map key")?;
            let v_layout = ShapeLayout::of(v_shape).ok_or("unsupported map val")?;
            if k_layout.slots.len() > 1 {
                let mut pk_slots = Vec::with_capacity(k_layout.slots.len());
                lower_map_key_slots(builder, k_shape, &regs[key.0], true, ctx_ptr, fault_block, helpers, &mut pk_slots)?;
                for (i, pk) in pk_slots.into_iter().enumerate() {
                    store_slot(builder, ctx_ptr, OFF_MAP_KEY_TMP, (i as i32) * 8, pk);
                }
                store_slots(builder, ctx_ptr, OFF_VEC_TMP, &regs[value.0], &v_layout.slots);
                let m_flag = builder.ins().iconst(types::I8, i64::from(moved));
                let call = helpers.call_map_put_tmp(builder, &[ctx_ptr, regs[source.0][0], m_flag]);
                let h = if moved { regs[source.0][0] } else { builder.inst_results(call)[0] };
                check_ctx_fault(builder, ctx_ptr, fault_block);
                return Ok(Some((*dest, vec![h])));
            }
            let mut pk_slots = Vec::with_capacity(1);
            lower_map_key_slots(builder, k_shape, &regs[key.0], true, ctx_ptr, fault_block, helpers, &mut pk_slots)?;
            let pk = pk_slots[0];
            if moved && v_layout.slots.len() == 1 && !needs_deep_clone(v_shape) {
                let pv = pack_slot_to_i64(builder, regs[value.0][0], v_layout.slots[0]);
                let ptr_ty = builder.func.dfg.value_type(ctx_ptr);
                let handle = regs[source.0][0];
                let hdrs = builder.ins().load(ptr_ty, MemFlags::trusted(), ctx_ptr, OFF_MAP_SCALAR_HEADERS_PTR);
                let h_off = builder.ins().ishl_imm(handle, 4);
                let hdr = builder.ins().iadd(hdrs, h_off);
                let wcap = builder.ins().uload32(MemFlags::trusted(), hdr, 12);
                let can_inline = builder.ins().icmp_imm(IntCC::NotEqual, wcap, 0);

                let fast_blk = builder.create_block();
                let scan_hdr = builder.create_block();
                let idx_param = builder.append_block_param(scan_hdr, types::I64);
                let scan_body = builder.create_block();
                let hit_blk = builder.create_block();
                let scan_next = builder.create_block();
                let slow_blk = builder.create_block();
                builder.set_cold_block(slow_blk);
                let done_blk = builder.create_block();

                builder.ins().brif(can_inline, fast_blk, &[], slow_blk, &[]);

                builder.switch_to_block(fast_blk);
                builder.seal_block(fast_blk);
                let data_ptr = builder.ins().load(ptr_ty, MemFlags::trusted(), hdr, 0);
                let len = builder.ins().uload32(MemFlags::trusted(), hdr, 8);
                let zero64 = builder.ins().iconst(types::I64, 0);
                builder.ins().jump(scan_hdr, &[zero64]);

                builder.switch_to_block(scan_hdr);
                let scan_done = builder.ins().icmp(IntCC::UnsignedGreaterThanOrEqual, idx_param, len);
                builder.ins().brif(scan_done, slow_blk, &[], scan_body, &[]);

                builder.switch_to_block(scan_body);
                builder.seal_block(scan_body);
                let e_off = builder.ins().ishl_imm(idx_param, 4);
                let slot_addr = builder.ins().iadd(data_ptr, e_off);
                let ek = builder.ins().load(types::I64, MemFlags::trusted(), slot_addr, 0);
                let hit = builder.ins().icmp(IntCC::Equal, ek, pk);
                builder.ins().brif(hit, hit_blk, &[], scan_next, &[]);

                builder.switch_to_block(hit_blk);
                builder.seal_block(hit_blk);
                builder.ins().store(MemFlags::trusted(), pv, slot_addr, 8);
                builder.ins().jump(done_blk, &[]);

                builder.switch_to_block(scan_next);
                builder.seal_block(scan_next);
                let next_idx = builder.ins().iadd_imm(idx_param, 1);
                builder.ins().jump(scan_hdr, &[next_idx]);
                builder.seal_block(scan_hdr);

                builder.switch_to_block(slow_blk);
                builder.seal_block(slow_blk);
                let m_flag = builder.ins().iconst(types::I8, 1);
                helpers.call_map_put1(builder, &[ctx_ptr, handle, pk, pv, m_flag]);
                check_ctx_fault(builder, ctx_ptr, fault_block);
                builder.ins().jump(done_blk, &[]);

                builder.switch_to_block(done_blk);
                builder.seal_block(done_blk);
                return Ok(Some((*dest, vec![handle])));
            }
            if moved && v_layout.slots.len() == 2 {
                let pv0 = pack_slot_to_i64(builder, regs[value.0][0], v_layout.slots[0]);
                let pv1 = pack_slot_to_i64(builder, regs[value.0][1], v_layout.slots[1]);
                let ptr_ty = builder.func.dfg.value_type(ctx_ptr);
                let handle = regs[source.0][0];
                let hdrs = builder.ins().load(ptr_ty, MemFlags::trusted(), ctx_ptr, OFF_MAP_SCALAR_HEADERS_PTR);
                let h_off = builder.ins().ishl_imm(handle, 4);
                let hdr = builder.ins().iadd(hdrs, h_off);
                let len = builder.ins().uload32(MemFlags::trusted(), hdr, 8);
                let wcap = builder.ins().uload32(MemFlags::trusted(), hdr, 12);
                let can_inline = builder.ins().icmp(IntCC::UnsignedLessThan, len, wcap);

                let fast_blk = builder.create_block();
                let scan_hdr = builder.create_block();
                let idx_param = builder.append_block_param(scan_hdr, types::I64);
                let scan_body = builder.create_block();
                let hit_blk = builder.create_block();
                let scan_next = builder.create_block();
                let append_blk = builder.create_block();
                let store_new_blk = builder.create_block();
                let slow_blk = builder.create_block();
                builder.set_cold_block(slow_blk);
                let done_blk = builder.create_block();

                builder.ins().brif(can_inline, fast_blk, &[], slow_blk, &[]);

                builder.switch_to_block(fast_blk);
                builder.seal_block(fast_blk);
                let data_ptr = builder.ins().load(ptr_ty, MemFlags::trusted(), hdr, 0);
                let zero64 = builder.ins().iconst(types::I64, 0);
                builder.ins().jump(scan_hdr, &[zero64]);

                builder.switch_to_block(scan_hdr);
                let scan_done = builder.ins().icmp(IntCC::UnsignedGreaterThanOrEqual, idx_param, len);
                builder.ins().brif(scan_done, append_blk, &[], scan_body, &[]);

                builder.switch_to_block(scan_body);
                builder.seal_block(scan_body);
                let off16 = builder.ins().ishl_imm(idx_param, 4);
                let off8 = builder.ins().ishl_imm(idx_param, 3);
                let e_off = builder.ins().iadd(off16, off8);
                let slot_addr = builder.ins().iadd(data_ptr, e_off);
                let ek = builder.ins().load(types::I64, MemFlags::trusted(), slot_addr, 0);
                let hit = builder.ins().icmp(IntCC::Equal, ek, pk);
                builder.ins().brif(hit, hit_blk, &[], scan_next, &[]);

                builder.switch_to_block(hit_blk);
                builder.seal_block(hit_blk);
                builder.ins().store(MemFlags::trusted(), pv0, slot_addr, 8);
                builder.ins().store(MemFlags::trusted(), pv1, slot_addr, 16);
                builder.ins().jump(done_blk, &[]);

                builder.switch_to_block(scan_next);
                builder.seal_block(scan_next);
                let next_idx = builder.ins().iadd_imm(idx_param, 1);
                builder.ins().jump(scan_hdr, &[next_idx]);
                builder.seal_block(scan_hdr);

                builder.switch_to_block(append_blk);
                builder.seal_block(append_blk);
                let heap = builder.ins().load(types::I64, MemFlags::trusted(), ctx_ptr, OFF_LIVE_BYTES);
                let limit = builder.ins().load(types::I64, MemFlags::trusted(), ctx_ptr, OFF_MEMORY_LIMIT);
                let room = builder.ins().isub(limit, heap);
                let le_limit = builder.ins().icmp(IntCC::UnsignedLessThanOrEqual, heap, limit);
                let ge_24 = builder.ins().icmp_imm(IntCC::UnsignedGreaterThanOrEqual, room, 24);
                let mem_ok = builder.ins().band(le_limit, ge_24);
                builder.ins().brif(mem_ok, store_new_blk, &[], slow_blk, &[]);

                builder.switch_to_block(store_new_blk);
                builder.seal_block(store_new_blk);
                let new_heap = builder.ins().iadd_imm(heap, 24);
                builder.ins().store(MemFlags::trusted(), new_heap, ctx_ptr, OFF_LIVE_BYTES);
                let a_off16 = builder.ins().ishl_imm(len, 4);
                let a_off8 = builder.ins().ishl_imm(len, 3);
                let a_off = builder.ins().iadd(a_off16, a_off8);
                let dst = builder.ins().iadd(data_ptr, a_off);
                builder.ins().store(MemFlags::trusted(), pk, dst, 0);
                builder.ins().store(MemFlags::trusted(), pv0, dst, 8);
                builder.ins().store(MemFlags::trusted(), pv1, dst, 16);
                let next_len = builder.ins().iadd_imm(len, 1);
                builder.ins().istore8(MemFlags::trusted(), next_len, data_ptr, 192);
                builder.ins().istore32(MemFlags::trusted(), next_len, hdr, 8);
                builder.ins().jump(done_blk, &[]);

                builder.switch_to_block(slow_blk);
                builder.seal_block(slow_blk);
                let m_flag = builder.ins().iconst(types::I8, 1);
                helpers.call_map_put_1x2(builder, &[ctx_ptr, handle, m_flag, pk, pv0, pv1]);
                check_ctx_fault(builder, ctx_ptr, fault_block);
                builder.ins().jump(done_blk, &[]);

                builder.switch_to_block(done_blk);
                builder.seal_block(done_blk);
                return Ok(Some((*dest, vec![handle])));
            }
            let m_flag = builder.ins().iconst(types::I8, i64::from(moved));
            let call = if v_layout.slots.len() == 1 {
                let pv = pack_slot_to_i64(builder, regs[value.0][0], v_layout.slots[0]);
                helpers.call_map_put1(builder, &[ctx_ptr, regs[source.0][0], pk, pv, m_flag])
            } else if v_layout.slots.len() == 2 {
                let pv0 = pack_slot_to_i64(builder, regs[value.0][0], v_layout.slots[0]);
                let pv1 = pack_slot_to_i64(builder, regs[value.0][1], v_layout.slots[1]);
                helpers.call_map_put_1x2(builder, &[ctx_ptr, regs[source.0][0], m_flag, pk, pv0, pv1])
            } else {
                store_slot(builder, ctx_ptr, OFF_MAP_KEY_TMP, 0, pk);
                store_slots(builder, ctx_ptr, OFF_VEC_TMP, &regs[value.0], &v_layout.slots);
                helpers.call_map_put_tmp(builder, &[ctx_ptr, regs[source.0][0], m_flag])
            };
            let h = if moved { regs[source.0][0] } else { builder.inst_results(call)[0] };
            check_ctx_fault(builder, ctx_ptr, fault_block);
            Ok(Some((*dest, vec![h])))
        }
        Op::MapGet { dest, source, key } => {
            let (k_shape, v_shape) = func.kinds[source.0].map_parts().map_err(|e| e.0)?;
            let k_layout = ShapeLayout::of(k_shape).ok_or("unsupported map key")?;
            let v_layout = ShapeLayout::of(v_shape).ok_or("unsupported map val")?;
            let opt_vals = if k_layout.slots.len() > 1 {
                let mut pk_slots = Vec::with_capacity(k_layout.slots.len());
                lower_map_key_slots(builder, k_shape, &regs[key.0], false, ctx_ptr, fault_block, helpers, &mut pk_slots)?;
                for (i, pk) in pk_slots.into_iter().enumerate() {
                    store_slot(builder, ctx_ptr, OFF_MAP_KEY_TMP, (i as i32) * 8, pk);
                }
                let call = helpers.call_map_get_tmp(builder, &[ctx_ptr, regs[source.0][0]]);
                let tag = builder.inst_results(call)[0];
                check_ctx_fault(builder, ctx_ptr, fault_block);
                let mut vals = Vec::with_capacity(1 + v_layout.slots.len());
                vals.push(tag);
                for i in 0..v_layout.slots.len() {
                    let raw = load_slot(builder, ctx_ptr, OFF_VEC_TMP, (i as i32) * 8);
                    vals.push(raw);
                }
                vals
            } else if *k_shape == ValueShape::HeapText && index_read.concat_key_pair.is_some() {
                let handle = regs[source.0][0];
                let (lh, rh) = index_read.concat_key_pair.unwrap();
                if v_layout.slots.len() == 1 {
                    let call = helpers.call_map_get_concat_text1(builder, &[ctx_ptr, handle, lh, rh]);
                    let tag = builder.inst_results(call)[0];
                    check_ctx_fault(builder, ctx_ptr, fault_block);
                    let val = builder.ins().load(types::I64, MemFlags::trusted(), ctx_ptr, OFF_WIDE_TMP);
                    vec![tag, val]
                } else {
                    let call = helpers.call_map_get_concat_text_tmp(builder, &[ctx_ptr, handle, lh, rh]);
                    let tag = builder.inst_results(call)[0];
                    check_ctx_fault(builder, ctx_ptr, fault_block);
                    let mut vals = Vec::with_capacity(1 + v_layout.slots.len());
                    vals.push(tag);
                    for i in 0..v_layout.slots.len() {
                        let raw = load_slot(builder, ctx_ptr, OFF_VEC_TMP, (i as i32) * 8);
                        vals.push(raw);
                    }
                    vals
                }
            } else if *k_shape == ValueShape::HeapText {
                let handle = regs[source.0][0];
                let text_key = regs[key.0][0];
                if v_layout.slots.len() == 1 {
                    let ptr_ty = builder.func.dfg.value_type(ctx_ptr);
                    let cset_ptr = builder.ins().load(ptr_ty, MemFlags::trusted(), ctx_ptr, OFF_CONST_TEXT_INDEX);
                    let has_cset = builder.ins().icmp_imm(IntCC::NotEqual, cset_ptr, 0);
                    let is_const = builder.ins().icmp_imm(IntCC::SignedLessThan, text_key, 0);
                    let can_fast = builder.ins().band(has_cset, is_const);

                    let check_small_blk = builder.create_block();
                    let scan_hdr = builder.create_block();
                    let idx_param = builder.append_block_param(scan_hdr, types::I64);
                    let scan_body = builder.create_block();
                    let found_blk = builder.create_block();
                    let scan_next = builder.create_block();
                    let not_found_blk = builder.create_block();
                    let slow_blk = builder.create_block();
                    builder.set_cold_block(slow_blk);
                    let merge_blk = builder.create_block();
                    let merge_tag = builder.append_block_param(merge_blk, types::I8);
                    let merge_val = builder.append_block_param(merge_blk, types::I64);

                    builder.ins().brif(can_fast, check_small_blk, &[], slow_blk, &[]);

                    builder.switch_to_block(check_small_blk);
                    builder.seal_block(check_small_blk);
                    let flip = builder.ins().iconst(types::I64, (CONST_TEXT_TAG | CONST_MAP_KEY_BIT) as i64);
                    let pk = builder.ins().bxor(text_key, flip);
                    let hdrs = builder.ins().load(ptr_ty, MemFlags::trusted(), ctx_ptr, OFF_MAP_SCALAR_HEADERS_PTR);
                    let h_off = builder.ins().ishl_imm(handle, 4);
                    let hdr = builder.ins().iadd(hdrs, h_off);
                    let data_ptr = builder.ins().load(ptr_ty, MemFlags::trusted(), hdr, 0);
                    let len = builder.ins().uload32(MemFlags::trusted(), hdr, 8);
                    let mut can_scan = builder.ins().icmp_imm(IntCC::UnsignedLessThanOrEqual, len, 8);
                    if needs_deep_clone(v_shape) {
                        let wcap = builder.ins().uload32(MemFlags::trusted(), hdr, 12);
                        let excl = builder.ins().icmp_imm(IntCC::NotEqual, wcap, 0);
                        can_scan = builder.ins().band(can_scan, excl);
                    }
                    let zero64 = builder.ins().iconst(types::I64, 0);
                    builder.ins().brif(can_scan, scan_hdr, &[zero64], slow_blk, &[]);

                    builder.switch_to_block(scan_hdr);
                    let done = builder.ins().icmp(IntCC::UnsignedGreaterThanOrEqual, idx_param, len);
                    builder.ins().brif(done, not_found_blk, &[], scan_body, &[]);

                    builder.switch_to_block(scan_body);
                    builder.seal_block(scan_body);
                    let e_off = builder.ins().ishl_imm(idx_param, 4);
                    let slot_addr = builder.ins().iadd(data_ptr, e_off);
                    let k = builder.ins().load(types::I64, MemFlags::trusted(), slot_addr, 0);
                    let hit = builder.ins().icmp(IntCC::Equal, k, pk);
                    builder.ins().brif(hit, found_blk, &[], scan_next, &[]);

                    builder.switch_to_block(found_blk);
                    builder.seal_block(found_blk);
                    let v = builder.ins().load(types::I64, MemFlags::trusted(), slot_addr, 8);
                    let one8 = builder.ins().iconst(types::I8, 1);
                    builder.ins().jump(merge_blk, &[one8, v]);

                    builder.switch_to_block(scan_next);
                    builder.seal_block(scan_next);
                    let next_idx = builder.ins().iadd_imm(idx_param, 1);
                    builder.ins().jump(scan_hdr, &[next_idx]);
                    builder.seal_block(scan_hdr);

                    builder.switch_to_block(not_found_blk);
                    builder.seal_block(not_found_blk);
                    let z8 = builder.ins().iconst(types::I8, 0);
                    let z64 = builder.ins().iconst(types::I64, 0);
                    builder.ins().jump(merge_blk, &[z8, z64]);

                    builder.switch_to_block(slow_blk);
                    builder.seal_block(slow_blk);
                    let call = helpers.call_map_get_text1(builder, &[ctx_ptr, handle, text_key]);
                    let slow_tag = builder.inst_results(call)[0];
                    check_ctx_fault(builder, ctx_ptr, fault_block);
                    let slow_val = builder.ins().load(types::I64, MemFlags::trusted(), ctx_ptr, OFF_WIDE_TMP);
                    builder.ins().jump(merge_blk, &[slow_tag, slow_val]);

                    builder.switch_to_block(merge_blk);
                    builder.seal_block(merge_blk);
                    vec![merge_tag, merge_val]
                } else {
                    let call = helpers.call_map_get_text_tmp(builder, &[ctx_ptr, handle, text_key]);
                    let tag = builder.inst_results(call)[0];
                    check_ctx_fault(builder, ctx_ptr, fault_block);
                    let mut vals = Vec::with_capacity(1 + v_layout.slots.len());
                    vals.push(tag);
                    for i in 0..v_layout.slots.len() {
                        let raw = load_slot(builder, ctx_ptr, OFF_VEC_TMP, (i as i32) * 8);
                        vals.push(raw);
                    }
                    vals
                }
            } else if v_layout.slots.len() == 1 {
                let mut pk_slots = Vec::with_capacity(1);
                lower_map_key_slots(builder, k_shape, &regs[key.0], false, ctx_ptr, fault_block, helpers, &mut pk_slots)?;
                let pk = pk_slots[0];
                let ptr_ty = builder.func.dfg.value_type(ctx_ptr);
                let handle = regs[source.0][0];
                let hdrs = builder.ins().load(ptr_ty, MemFlags::trusted(), ctx_ptr, OFF_MAP_SCALAR_HEADERS_PTR);
                let h_off = builder.ins().ishl_imm(handle, 4);
                let hdr = builder.ins().iadd(hdrs, h_off);
                let data_ptr = builder.ins().load(ptr_ty, MemFlags::trusted(), hdr, 0);
                let len = builder.ins().uload32(MemFlags::trusted(), hdr, 8);
                let mut is_small = builder.ins().icmp_imm(IntCC::UnsignedLessThanOrEqual, len, 8);
                if needs_deep_clone(v_shape) {
                    let wcap = builder.ins().uload32(MemFlags::trusted(), hdr, 12);
                    let excl = builder.ins().icmp_imm(IntCC::NotEqual, wcap, 0);
                    is_small = builder.ins().band(is_small, excl);
                }

                let scan_hdr = builder.create_block();
                let idx_param = builder.append_block_param(scan_hdr, types::I64);
                let scan_body = builder.create_block();
                let found_blk = builder.create_block();
                let scan_next = builder.create_block();
                let not_found_blk = builder.create_block();
                let slow_blk = builder.create_block();
                let merge_blk = builder.create_block();
                let merge_tag = builder.append_block_param(merge_blk, types::I8);
                let merge_val = builder.append_block_param(merge_blk, types::I64);

                let zero64 = builder.ins().iconst(types::I64, 0);
                builder.ins().brif(is_small, scan_hdr, &[zero64], slow_blk, &[]);

                builder.switch_to_block(scan_hdr);
                let done = builder.ins().icmp(IntCC::UnsignedGreaterThanOrEqual, idx_param, len);
                builder.ins().brif(done, not_found_blk, &[], scan_body, &[]);

                builder.switch_to_block(scan_body);
                builder.seal_block(scan_body);
                let e_off = builder.ins().ishl_imm(idx_param, 4);
                let slot_addr = builder.ins().iadd(data_ptr, e_off);
                let k = builder.ins().load(types::I64, MemFlags::trusted(), slot_addr, 0);
                let hit = builder.ins().icmp(IntCC::Equal, k, pk);
                builder.ins().brif(hit, found_blk, &[], scan_next, &[]);

                builder.switch_to_block(found_blk);
                builder.seal_block(found_blk);
                let v = builder.ins().load(types::I64, MemFlags::trusted(), slot_addr, 8);
                let one8 = builder.ins().iconst(types::I8, 1);
                builder.ins().jump(merge_blk, &[one8, v]);

                builder.switch_to_block(scan_next);
                builder.seal_block(scan_next);
                let next_idx = builder.ins().iadd_imm(idx_param, 1);
                builder.ins().jump(scan_hdr, &[next_idx]);
                builder.seal_block(scan_hdr);

                builder.switch_to_block(not_found_blk);
                builder.seal_block(not_found_blk);
                let z8 = builder.ins().iconst(types::I8, 0);
                let z64 = builder.ins().iconst(types::I64, 0);
                builder.ins().jump(merge_blk, &[z8, z64]);

                builder.switch_to_block(slow_blk);
                builder.seal_block(slow_blk);
                let call = helpers.call_map_get1(builder, &[ctx_ptr, handle, pk]);
                let slow_tag = builder.inst_results(call)[0];
                check_ctx_fault(builder, ctx_ptr, fault_block);
                let slow_val = builder.ins().load(types::I64, MemFlags::trusted(), ctx_ptr, OFF_WIDE_TMP);
                builder.ins().jump(merge_blk, &[slow_tag, slow_val]);

                builder.switch_to_block(merge_blk);
                builder.seal_block(merge_blk);
                vec![merge_tag, merge_val]
            } else if v_layout.slots.len() == 2 {
                let mut pk_slots = Vec::with_capacity(1);
                lower_map_key_slots(builder, k_shape, &regs[key.0], false, ctx_ptr, fault_block, helpers, &mut pk_slots)?;
                let pk = pk_slots[0];
                let ptr_ty = builder.func.dfg.value_type(ctx_ptr);
                let handle = regs[source.0][0];
                let hdrs = builder.ins().load(ptr_ty, MemFlags::trusted(), ctx_ptr, OFF_MAP_SCALAR_HEADERS_PTR);
                let h_off = builder.ins().ishl_imm(handle, 4);
                let hdr = builder.ins().iadd(hdrs, h_off);
                let data_ptr = builder.ins().load(ptr_ty, MemFlags::trusted(), hdr, 0);
                let len = builder.ins().uload32(MemFlags::trusted(), hdr, 8);
                let mut is_small = builder.ins().icmp_imm(IntCC::UnsignedLessThanOrEqual, len, 8);
                if needs_deep_clone(v_shape) {
                    let wcap = builder.ins().uload32(MemFlags::trusted(), hdr, 12);
                    let excl = builder.ins().icmp_imm(IntCC::NotEqual, wcap, 0);
                    is_small = builder.ins().band(is_small, excl);
                }

                let scan_hdr = builder.create_block();
                let idx_param = builder.append_block_param(scan_hdr, types::I64);
                let scan_body = builder.create_block();
                let found_blk = builder.create_block();
                let scan_next = builder.create_block();
                let not_found_blk = builder.create_block();
                let slow_blk = builder.create_block();
                builder.set_cold_block(slow_blk);
                let merge_blk = builder.create_block();
                let merge_tag = builder.append_block_param(merge_blk, types::I8);
                let merge_v0 = builder.append_block_param(merge_blk, types::I64);
                let merge_v1 = builder.append_block_param(merge_blk, types::I64);

                let zero64 = builder.ins().iconst(types::I64, 0);
                builder.ins().brif(is_small, scan_hdr, &[zero64], slow_blk, &[]);

                builder.switch_to_block(scan_hdr);
                let done = builder.ins().icmp(IntCC::UnsignedGreaterThanOrEqual, idx_param, len);
                builder.ins().brif(done, not_found_blk, &[], scan_body, &[]);

                builder.switch_to_block(scan_body);
                builder.seal_block(scan_body);
                let off16 = builder.ins().ishl_imm(idx_param, 4);
                let off8 = builder.ins().ishl_imm(idx_param, 3);
                let e_off = builder.ins().iadd(off16, off8);
                let slot_addr = builder.ins().iadd(data_ptr, e_off);
                let k = builder.ins().load(types::I64, MemFlags::trusted(), slot_addr, 0);
                let hit = builder.ins().icmp(IntCC::Equal, k, pk);
                builder.ins().brif(hit, found_blk, &[], scan_next, &[]);

                builder.switch_to_block(found_blk);
                builder.seal_block(found_blk);
                let v0 = builder.ins().load(types::I64, MemFlags::trusted(), slot_addr, 8);
                let v1 = builder.ins().load(types::I64, MemFlags::trusted(), slot_addr, 16);
                let one8 = builder.ins().iconst(types::I8, 1);
                builder.ins().jump(merge_blk, &[one8, v0, v1]);

                builder.switch_to_block(scan_next);
                builder.seal_block(scan_next);
                let next_idx = builder.ins().iadd_imm(idx_param, 1);
                builder.ins().jump(scan_hdr, &[next_idx]);
                builder.seal_block(scan_hdr);

                builder.switch_to_block(not_found_blk);
                builder.seal_block(not_found_blk);
                let z8 = builder.ins().iconst(types::I8, 0);
                let z64 = builder.ins().iconst(types::I64, 0);
                builder.ins().jump(merge_blk, &[z8, z64, z64]);

                builder.switch_to_block(slow_blk);
                builder.seal_block(slow_blk);
                store_slot(builder, ctx_ptr, OFF_MAP_KEY_TMP, 0, pk);
                let call = helpers.call_map_get_tmp(builder, &[ctx_ptr, handle]);
                let slow_tag = builder.inst_results(call)[0];
                check_ctx_fault(builder, ctx_ptr, fault_block);
                let slow_v0 = load_slot(builder, ctx_ptr, OFF_VEC_TMP, 0);
                let slow_v1 = load_slot(builder, ctx_ptr, OFF_VEC_TMP, 8);
                builder.ins().jump(merge_blk, &[slow_tag, slow_v0, slow_v1]);

                builder.switch_to_block(merge_blk);
                builder.seal_block(merge_blk);
                vec![merge_tag, merge_v0, merge_v1]
            } else {
                let mut pk_slots = Vec::with_capacity(1);
                lower_map_key_slots(builder, k_shape, &regs[key.0], false, ctx_ptr, fault_block, helpers, &mut pk_slots)?;
                let pk = pk_slots[0];
                store_slot(builder, ctx_ptr, OFF_MAP_KEY_TMP, 0, pk);
                let call = helpers.call_map_get_tmp(builder, &[ctx_ptr, regs[source.0][0]]);
                let tag = builder.inst_results(call)[0];
                check_ctx_fault(builder, ctx_ptr, fault_block);
                let mut vals = Vec::with_capacity(1 + v_layout.slots.len());
                vals.push(tag);
                for i in 0..v_layout.slots.len() {
                    let raw = load_slot(builder, ctx_ptr, OFF_VEC_TMP, (i as i32) * 8);
                    vals.push(raw);
                }
                vals
            };
            let opt_vals = pack_tagged_option_vals(builder, v_shape, opt_vals[0], &opt_vals[1..]);
            if !index_read.elide_clone && needs_deep_clone(v_shape) {
                let cloned = lower_deep_clone(
                    builder,
                    &func.kinds[dest.0],
                    &opt_vals,
                    ctx_ptr,
                    fault_block,
                    helpers,
                    clone_shapes,
                )?;
                Ok(Some((*dest, cloned)))
            } else {
                Ok(Some((*dest, opt_vals)))
            }
        }
        Op::Len { dest, source } => {
            if let ValueShape::Array(elem, len) = &func.kinds[source.0] {
                if super::is_inline_array(elem, *len) {
                    let c = builder.ins().iconst(types::I64, *len as i64);
                    return Ok(Some((*dest, vec![c])));
                }
            }
            if matches!(&func.kinds[source.0], ValueShape::Slice(_)) {
                let len = builder.ins().band_imm(regs[source.0][1], 0xFFFF_FFFF);
                return Ok(Some((*dest, vec![len])));
            }
            let offset = match &func.kinds[source.0] {
                ValueShape::Binary => Some(OFF_BINARY_HEADERS_PTR),
                ValueShape::Vector(_) | ValueShape::Array(_, _) => Some(OFF_VEC_HEADERS_PTR),
                _ => None,
            };
            if let Some(offset) = offset {
                let hdr = sequence_header(builder, ctx_ptr, regs[source.0][0], offset);
                let len = if offset == OFF_VEC_HEADERS_PTR {
                    builder.ins().uload32(MemFlags::trusted(), hdr, 8)
                } else {
                    builder.ins().load(types::I64, MemFlags::trusted(), hdr, 8)
                };
                return Ok(Some((*dest, vec![len])));
            }
            if matches!(&func.kinds[source.0], ValueShape::Map(_)) {
                let handle = regs[source.0][0];
                let hdr = sequence_header(builder, ctx_ptr, handle, OFF_MAP_SCALAR_HEADERS_PTR);
                let len = builder.ins().uload32(MemFlags::trusted(), hdr, 8);
                let is_small = builder.ins().icmp_imm(IntCC::UnsignedLessThanOrEqual, len, 8);
                let slow_blk = builder.create_block();
                builder.set_cold_block(slow_blk);
                let done_blk = builder.create_block();
                let out_len = builder.append_block_param(done_blk, types::I64);
                builder.ins().brif(is_small, done_blk, &[len], slow_blk, &[]);
                builder.switch_to_block(slow_blk);
                builder.seal_block(slow_blk);
                let callee = helpers.map_len(builder.func);
                let call = builder.ins().call(callee, &[ctx_ptr, handle]);
                let slow_len = builder.inst_results(call)[0];
                builder.ins().jump(done_blk, &[slow_len]);
                builder.switch_to_block(done_blk);
                builder.seal_block(done_blk);
                return Ok(Some((*dest, vec![out_len])));
            }
            let callee = match &func.kinds[source.0] {
                ValueShape::Text | ValueShape::HeapText => helpers.text_len(builder.func),
                other => return Err(format!("unsupported Len shape {other:?}")),
            };
            let call = builder.ins().call(callee, &[ctx_ptr, regs[source.0][0]]);
            Ok(Some((*dest, vec![builder.inst_results(call)[0]])))
        }
        Op::Index { dest, source, index } => {
            let shape = &func.kinds[source.0];
            if let ValueShape::Map(_) = shape {
                let (key, value) = shape.map_parts().map_err(|e| e.0)?;
                let k_slots = ShapeLayout::of(key).ok_or("unsupported map key")?.slots.len();
                let is_text = builder.ins().iconst(types::I8, i64::from(*key == ValueShape::HeapText));
                helpers.call_map_at(builder, &[ctx_ptr, regs[source.0][0], regs[index.0][0], is_text]);
                check_ctx_fault(builder, ctx_ptr, fault_block);
                let layout = ShapeLayout::of(&func.kinds[dest.0]).ok_or("unsupported Map entry")?;
                let mut entry = Vec::with_capacity(layout.slots.len());
                for (slot, ty) in layout.slots.into_iter().enumerate() {
                    let word = load_slot(builder, ctx_ptr, OFF_VEC_TMP, slot as i32 * 8);
                    entry.push(unpack_slot_from_i64(builder, word, ty));
                }
                if matches!(key, ValueShape::Struct { .. }) || matches!(key, ValueShape::Array(e, n) if super::is_inline_array(e, *n)) {
                    let mut text_offsets = Vec::new();
                    map_key_text_slot_offsets(key, 0, &mut text_offsets);
                    for off in text_offsets {
                        let call = helpers.call_map_key_to_text(builder, &[ctx_ptr, entry[off]]);
                        entry[off] = builder.inst_results(call)[0];
                        check_ctx_fault(builder, ctx_ptr, fault_block);
                    }
                }
                if !index_read.elide_clone && needs_deep_clone(value) {
                    let cloned = lower_clone_value(builder, value, &entry[k_slots..], ctx_ptr, fault_block, helpers, clone_shapes)?;
                    entry.truncate(k_slots);
                    entry.extend(cloned);
                }
                return Ok(Some((*dest, entry)));
            }
            if let ValueShape::Array(elem, arr_len) = shape {
                if super::is_inline_array(elem, *arr_len) {
                    let layout = ShapeLayout::of(elem).ok_or("unsupported inline array elem")?;
                    let nslots = layout.slots.len();
                    let idx = regs[index.0][0];
                    if !index_read.guarded {
                        let oob = builder.ins().icmp_imm(IntCC::UnsignedGreaterThanOrEqual, idx, *arr_len as i64);
                        trap_if(builder, oob, fault_block, FAULT_BOUNDS);
                    }
                    let out: Vec<ClifVal> = if let Some(c) = const_ints[index.0].filter(|&c| (c as usize) < *arr_len) {
                        let ci = c as usize;
                        regs[source.0][ci * nslots..(ci + 1) * nslots].to_vec()
                    } else {
                        let total_slots = *arr_len * nslots;
                        let ss = builder.create_sized_stack_slot(StackSlotData::new(
                            StackSlotKind::ExplicitSlot,
                            (total_slots * 8) as u32,
                            3,
                        ));
                        for i in 0..*arr_len {
                            for (j, &ty) in layout.slots.iter().enumerate() {
                                let w = pack_slot_to_i64(builder, regs[source.0][i * nslots + j], ty);
                                builder.ins().stack_store(w, ss, ((i * nslots + j) * 8) as i32);
                            }
                        }
                        let ptr_ty = builder.func.dfg.value_type(ctx_ptr);
                        let base_addr = builder.ins().stack_addr(ptr_ty, ss, 0);
                        let byte_stride = (nslots as i64) * 8;
                        let elem_off = if (byte_stride as u64).is_power_of_two() {
                            builder.ins().ishl_imm(idx, (byte_stride as u64).trailing_zeros() as i64)
                        } else {
                            builder.ins().imul_imm(idx, byte_stride)
                        };
                        let address = builder.ins().iadd(base_addr, elem_off);
                        let mut loaded = Vec::with_capacity(nslots);
                        for (j, &ty) in layout.slots.iter().enumerate() {
                            let raw = builder.ins().load(types::I64, MemFlags::trusted(), address, (j * 8) as i32);
                            loaded.push(unpack_slot_from_i64(builder, raw, ty));
                        }
                        loaded
                    };
                    if !index_read.elide_clone && !index_read.lens_in_place && needs_deep_clone(elem) {
                        let cloned = lower_clone_value(
                            builder,
                            elem,
                            &out,
                            ctx_ptr,
                            fault_block,
                            helpers,
                            clone_shapes,
                        )?;
                        return Ok(Some((*dest, cloned)));
                    }
                    return Ok(Some((*dest, out)));
                }
            }
            let mut idx = regs[index.0][0];
            let data = if matches!(shape, ValueShape::Slice(_)) {
                if let Some((hoisted_ptr, hoisted_len)) = index_read.view {
                    if !index_read.guarded {
                        let oob = builder.ins().icmp(IntCC::UnsignedGreaterThanOrEqual, idx, hoisted_len);
                        trap_if(builder, oob, fault_block, FAULT_BOUNDS);
                    }
                    hoisted_ptr
                } else {
                    // `P0-1 × P0-4` guardrail ②: bounds-check `idx >= (w1 & 0xFFFF_FFFF)` BEFORE
                    // dereferencing `vec_headers[w0]`, guaranteeing `len > 0 && w0 != u64::MAX`.
                    let w0 = regs[source.0][0];
                    let w1 = regs[source.0][1];
                    let len = builder.ins().band_imm(w1, 0xFFFF_FFFF);
                    if !index_read.guarded {
                        let oob = builder.ins().icmp(IntCC::UnsignedGreaterThanOrEqual, idx, len);
                        trap_if(builder, oob, fault_block, FAULT_BOUNDS);
                    }
                    let start = builder.ins().ushr_imm(w1, 32);
                    idx = builder.ins().iadd(start, idx);
                    let header = sequence_header(builder, ctx_ptr, w0, OFF_VEC_HEADERS_PTR);
                    let ptr_ty = builder.func.dfg.value_type(ctx_ptr);
                    builder.ins().load(ptr_ty, MemFlags::trusted(), header, 0)
                }
            } else {
                let offset = if *shape == ValueShape::Binary { OFF_BINARY_HEADERS_PTR } else { OFF_VEC_HEADERS_PTR };
                if index_read.lens_in_place && offset == OFF_VEC_HEADERS_PTR {
                    let h = regs[source.0][0];
                    let hdr0 = sequence_header(builder, ctx_ptr, h, OFF_VEC_HEADERS_PTR);
                    let fcap = builder.ins().uload32(MemFlags::trusted(), hdr0, 12);
                    let ok_blk = builder.create_block();
                    let detach_blk = builder.create_block();
                    builder.set_cold_block(detach_blk);
                    builder.ins().brif(fcap, ok_blk, &[], detach_blk, &[]);
                    builder.switch_to_block(detach_blk);
                    builder.seal_block(detach_blk);
                    helpers.call_vec_ensure_owned_inplace(builder, &[ctx_ptr, h]);
                    check_ctx_fault(builder, ctx_ptr, fault_block);
                    builder.ins().jump(ok_blk, &[]);
                    builder.switch_to_block(ok_blk);
                    builder.seal_block(ok_blk);
                }
                let (data, len) = if index_read.lens_in_place {
                    let header = sequence_header(builder, ctx_ptr, regs[source.0][0], offset);
                    let ptr_ty = builder.func.dfg.value_type(ctx_ptr);
                    let data = builder.ins().load(ptr_ty, MemFlags::trusted(), header, 0);
                    let len = builder.ins().uload32(MemFlags::trusted(), header, 8);
                    (data, len)
                } else {
                    index_read.view.unwrap_or_else(|| {
                        let header = sequence_header(builder, ctx_ptr, regs[source.0][0], offset);
                        let ptr_ty = builder.func.dfg.value_type(ctx_ptr);
                        let data = builder.ins().load(ptr_ty, MemFlags::trusted(), header, 0);
                        let len = if offset == OFF_VEC_HEADERS_PTR {
                            builder.ins().uload32(MemFlags::trusted(), header, 8)
                        } else {
                            builder.ins().load(types::I64, MemFlags::trusted(), header, 8)
                        };
                        (data, len)
                    })
                };
                if !index_read.guarded {
                    let oob = builder.ins().icmp(IntCC::UnsignedGreaterThanOrEqual, idx, len);
                    trap_if(builder, oob, fault_block, FAULT_BOUNDS);
                }
                data
            };
            match shape {
                ValueShape::Binary => {
                    let address = builder.ins().iadd(data, idx);
                    let byte = builder.ins().uload8(types::I64, MemFlags::trusted(), address, 0);
                    Ok(Some((*dest, vec![byte])))
                }
                ValueShape::Vector(elem) | ValueShape::Array(elem, _) | ValueShape::Slice(elem) => {
                    let out = if let Some((stride, signed)) = super::packed_stride_info(elem) {
                        let shift = stride.trailing_zeros() as i64;
                        let offset = if shift == 0 { idx } else { builder.ins().ishl_imm(idx, shift) };
                        let address = builder.ins().iadd(data, offset);
                        vec![load_packed_scalar_typed(builder, elem, stride, signed, address)]
                    } else {
                        let layout = ShapeLayout::of(elem).ok_or("unsupported vec elem")?;
                        let byte_stride = (layout.slots.len() as i64) * 8;
                        let offset = if (byte_stride as u64).is_power_of_two() {
                            builder.ins().ishl_imm(idx, (byte_stride as u64).trailing_zeros() as i64)
                        } else {
                            builder.ins().imul_imm(idx, byte_stride)
                        };
                        let address = builder.ins().iadd(data, offset);
                        let mut out = Vec::with_capacity(layout.slots.len());
                        for (i, ty) in layout.slots.into_iter().enumerate() {
                            let raw = builder.ins().load(types::I64, MemFlags::trusted(), address, 8 * i as i32);
                            out.push(unpack_slot_from_i64(builder, raw, ty));
                        }
                        out
                    };
                    if !index_read.elide_clone && !index_read.lens_in_place && needs_deep_clone(elem) {
                        let cloned = lower_clone_value(
                            builder,
                            elem,
                            &out,
                            ctx_ptr,
                            fault_block,
                            helpers,
                            clone_shapes,
                        )?;
                        Ok(Some((*dest, cloned)))
                    } else {
                        Ok(Some((*dest, out)))
                    }
                }
                other => Err(format!("unsupported Index shape {other:?}")),
            }
        }
        Op::Record { dest, fields } => {
            let mut vals = Vec::new();
            for f in fields {
                vals.extend_from_slice(&regs[f.0]);
            }
            Ok(Some((*dest, vals)))
        }
        Op::Field { dest, source, index } => {
            let (off, len) = ShapeLayout::field_range(&func.kinds[source.0], *index)
                .ok_or("invalid struct field range")?;
            Ok(Some((*dest, regs[source.0][off..off + len].to_vec())))
        }
        Op::WithField { dest, source, index, value } => {
            let (off, len) = ShapeLayout::field_range(&func.kinds[source.0], *index)
                .ok_or("invalid struct field range")?;
            let mut vals = regs[source.0].clone();
            vals[off..off + len].copy_from_slice(&regs[value.0]);
            Ok(Some((*dest, vals)))
        }
        Op::Make { dest, variant, payload } => {
            let dest_shape = &func.kinds[dest.0];
            let layout = ShapeLayout::of(dest_shape).ok_or("unsupported sum shape")?;
            let (tag, payload_shape) = ShapeLayout::variant_info(dest_shape, *variant)
                .ok_or("invalid sum variant")?;
            if let ValueShape::Option(inner) = dest_shape {
                if super::has_u64_max_niche(inner) {
                    let v = if tag == 0 {
                        builder.ins().iconst(types::I64, -1)
                    } else {
                        let p_reg = payload.ok_or("missing Option Some payload")?;
                        let p_layout = ShapeLayout::of(inner).ok_or("unsupported niche Option inner")?;
                        pack_slot_to_i64(builder, regs[p_reg.0][0], p_layout.slots[0])
                    };
                    return Ok(Some((*dest, vec![v])));
                }
                if super::is_niche_bool_option_inner(inner) {
                    let v = if tag == 0 {
                        builder.ins().iconst(types::I8, 2)
                    } else {
                        let p_reg = payload.ok_or("missing Option<bool> Some payload")?;
                        regs[p_reg.0][0]
                    };
                    return Ok(Some((*dest, vec![v])));
                }
            }
            let mut vals = Vec::with_capacity(layout.slots.len());
            vals.push(builder.ins().iconst(layout.slots[0], i64::from(tag)));
            if let (Some(p_reg), Some(p_shape)) = (payload, payload_shape) {
                let p_layout = ShapeLayout::of(p_shape).ok_or("unsupported payload shape")?;
                if super::is_enum_shape_cold_payload(dest_shape, p_shape) {
                    store_slots(builder, ctx_ptr, OFF_VEC_TMP, &regs[p_reg.0], &p_layout.slots);
                    let es = builder.ins().iconst(types::I32, p_layout.slots.len() as i64);
                    let one64 = builder.ins().iconst(types::I64, 1);
                    let sid = if needs_deep_clone(p_shape) { intern_clone_shape(clone_shapes, p_shape) } else { u32::MAX };
                    let shape_id_v = builder.ins().iconst(types::I32, i64::from(sid));
                    let one8 = builder.ins().iconst(types::I8, 1);
                    let call = helpers.call_vec_from_inline_tmp(builder, &[ctx_ptr, es, one64, one64, shape_id_v, one8]);
                    let vec_h = builder.inst_results(call)[0];
                    check_ctx_fault(builder, ctx_ptr, fault_block);
                    vals.push(vec_h);
                } else {
                    for (&v, &ty) in regs[p_reg.0].iter().zip(p_layout.slots.iter()) {
                        vals.push(pack_slot_to_i64(builder, v, ty));
                    }
                }
            }
            while vals.len() < layout.slots.len() {
                vals.push(builder.ins().iconst(types::I64, 0));
            }
            Ok(Some((*dest, vals)))
        }
        Op::Test { dest, source, variant } => {
            let src_shape = &func.kinds[source.0];
            let (tag, _) = ShapeLayout::variant_info(src_shape, *variant)
                .ok_or("invalid sum variant")?;
            let actual = regs[source.0][0];
            if let ValueShape::Option(inner) = src_shape {
                if super::has_u64_max_niche(inner) {
                    let cc = if tag == 0 { IntCC::Equal } else { IntCC::NotEqual };
                    let eq = builder.ins().icmp_imm(cc, actual, -1);
                    return Ok(Some((*dest, vec![eq])));
                }
                if super::is_niche_bool_option_inner(inner) {
                    let cc = if tag == 0 { IntCC::Equal } else { IntCC::NotEqual };
                    let eq = builder.ins().icmp_imm(cc, actual, 2);
                    return Ok(Some((*dest, vec![eq])));
                }
            }
            let eq = builder.ins().icmp_imm(IntCC::Equal, actual, i64::from(tag));
            Ok(Some((*dest, vec![eq])))
        }
        Op::Extract { dest, source, variant } => {
            let src_shape = &func.kinds[source.0];
            let (tag, payload_shape) = ShapeLayout::variant_info(src_shape, *variant)
                .ok_or("invalid sum variant")?;
            let p_shape = payload_shape.ok_or("extract on unit variant")?;
            let p_layout = ShapeLayout::of(p_shape).ok_or("unsupported payload shape")?;
            if let ValueShape::Option(inner) = src_shape {
                if super::has_u64_max_niche(inner) {
                    let raw = regs[source.0][0];
                    let is_none = builder.ins().icmp_imm(IntCC::Equal, raw, -1);
                    trap_if(builder, is_none, fault_block, FAULT_WRONG_VARIANT);
                    let v = unpack_slot_from_i64(builder, raw, p_layout.slots[0]);
                    return Ok(Some((*dest, vec![v])));
                }
                if super::is_niche_bool_option_inner(inner) {
                    let raw = regs[source.0][0];
                    let is_none = builder.ins().icmp_imm(IntCC::Equal, raw, 2);
                    trap_if(builder, is_none, fault_block, FAULT_WRONG_VARIANT);
                    return Ok(Some((*dest, vec![raw])));
                }
            }
            let actual_tag = regs[source.0][0];
            let mismatch = builder.ins().icmp_imm(IntCC::NotEqual, actual_tag, i64::from(tag));
            trap_if(builder, mismatch, fault_block, FAULT_WRONG_VARIANT);
            if super::is_enum_shape_cold_payload(src_shape, p_shape) {
                let vec_h = regs[source.0][1];
                let hdr = sequence_header(builder, ctx_ptr, vec_h, OFF_VEC_HEADERS_PTR);
                let ptr_ty = builder.func.dfg.value_type(ctx_ptr);
                let data_ptr = builder.ins().load(ptr_ty, MemFlags::trusted(), hdr, 0);
                let mut vals = Vec::with_capacity(p_layout.slots.len());
                for (i, &ty) in p_layout.slots.iter().enumerate() {
                    let raw = builder.ins().load(types::I64, MemFlags::trusted(), data_ptr, (i * 8) as i32);
                    vals.push(unpack_slot_from_i64(builder, raw, ty));
                }
                if !index_read.elide_clone && needs_deep_clone(p_shape) && !moved {
                    // Note: Extract on Enum value borrows/copies slots just like inline Extract.
                }
                return Ok(Some((*dest, vals)));
            }
            let vals = regs[source.0][1..1 + p_layout.slots.len()]
                .iter()
                .zip(p_layout.slots.iter().copied())
                .map(|(&raw, ty)| unpack_slot_from_i64(builder, raw, ty))
                .collect();
            Ok(Some((*dest, vals)))
        }
        Op::Equal { dest, left, right } => {
            let shape = &func.kinds[left.0];
            if matches!(shape, ValueShape::Text | ValueShape::HeapText) {
                let eq = emit_text_eq_fast(builder, ctx_ptr, regs[left.0][0], regs[right.0][0], const_texts, helpers);
                return Ok(Some((*dest, vec![eq])));
            }
            let eq = lower_equal(builder, ctx_ptr, helpers, fault_block, shape, &regs[left.0], &regs[right.0], clone_shapes);
            Ok(Some((*dest, vec![eq])))
        }
        Op::Unary { dest, op, value } => {
            let shape = &func.kinds[value.0];
            let dst_shape = &func.kinds[dest.0];
            if *op == Unary::ToU64Bits {
                return Ok(Some((*dest, vec![regs[value.0][0]])));
            }
            if *op == Unary::IntCast {
                let src_wide = matches!(shape, ValueShape::Wide(_));
                let dst_wide = matches!(dst_shape, ValueShape::Wide(_));
                let out = match (src_wide, dst_wide) {
                    (true, true) => vec![regs[value.0][0], regs[value.0][1]],
                    (true, false) => vec![regs[value.0][0]],
                    (false, true) => {
                        let lo = regs[value.0][0];
                        let src_signed = matches!(shape, ValueShape::I64)
                            || matches!(shape, ValueShape::Narrow(k) if k.signed());
                        let hi = if src_signed {
                            builder.ins().sshr_imm(lo, 63)
                        } else {
                            builder.ins().iconst(types::I64, 0)
                        };
                        vec![lo, hi]
                    }
                    (false, false) => vec![regs[value.0][0]],
                };
                return Ok(Some((*dest, out)));
            }
            if let ValueShape::Wide(kind) = shape {
                let wide_op = helpers.wide_op(builder.func);
                let out = lower_wide_unary(builder, *op, *kind, &regs[value.0], ctx_ptr, fault_block, wide_op)?;
                return Ok(Some((*dest, out)));
            }
            let out = lower_unary(builder, *op, shape, regs[value.0][0], fault_block)?;
            Ok(Some((*dest, vec![out])))
        }
        Op::Binary { dest, op, left, right } => {
            let shape = &func.kinds[left.0];
            if matches!(shape, ValueShape::Text | ValueShape::HeapText) && *op == Binary::NotEqual {
                let eq = emit_text_eq_fast(builder, ctx_ptr, regs[left.0][0], regs[right.0][0], const_texts, helpers);
                let ne = builder.ins().bxor_imm(eq, 1);
                return Ok(Some((*dest, vec![ne])));
            }
            if let ValueShape::Wide(kind) = shape {
                let wide_op = helpers.wide_op(builder.func);
                let out = lower_wide_binary(
                    builder,
                    *op,
                    *kind,
                    &regs[left.0],
                    &regs[right.0],
                    ctx_ptr,
                    fault_block,
                    wide_op,
                )?;
                return Ok(Some((*dest, out)));
            }
            let out = lower_binary(
                builder,
                *op,
                shape,
                regs[left.0][0],
                regs[right.0][0],
                const_ints[right.0],
                fault_block,
                helpers,
            )?;
            Ok(Some((*dest, vec![out])))
        }
        _ => Err(format!("unsupported op in Cranelift JIT: {op:?}")),
    }
}

fn shape_has_handle_eq(shape: &ValueShape) -> bool {
    match shape {
        ValueShape::Array(elem, len) if super::is_inline_array(elem, *len) => shape_has_handle_eq(elem),
        ValueShape::Text
        | ValueShape::HeapText
        | ValueShape::Binary
        | ValueShape::Vector(_)
        | ValueShape::Array(_, _)
        | ValueShape::Slice(_)
        | ValueShape::Map(_) => true,
        ValueShape::Struct { fields, .. } => fields.iter().any(|(_, f)| shape_has_handle_eq(f)),
        ValueShape::Option(inner) => shape_has_handle_eq(inner),
        ValueShape::Result(ok, err) => shape_has_handle_eq(ok) || shape_has_handle_eq(err),
        ValueShape::Enum { variants, .. } => {
            super::has_indirect_enum_variant(shape)
                || variants.iter().any(|(_, p)| p.as_ref().is_some_and(shape_has_handle_eq))
        }
        _ => false,
    }
}

fn lower_equal_flat(builder: &mut FunctionBuilder, lhs: &[ClifVal], rhs: &[ClifVal]) -> ClifVal {
    let mut acc = builder.ins().iconst(types::I8, 1);
    for (&a, &b) in lhs.iter().zip(rhs.iter()) {
        let eq = match builder.func.dfg.value_type(a) {
            types::F32 => {
                let ab = builder.ins().bitcast(types::I32, MemFlags::new(), a);
                let bb = builder.ins().bitcast(types::I32, MemFlags::new(), b);
                builder.ins().icmp(IntCC::Equal, ab, bb)
            }
            types::F64 => {
                let ab = builder.ins().bitcast(types::I64, MemFlags::new(), a);
                let bb = builder.ins().bitcast(types::I64, MemFlags::new(), b);
                builder.ins().icmp(IntCC::Equal, ab, bb)
            }
            _ => builder.ins().icmp(IntCC::Equal, a, b),
        };
        acc = builder.ins().band(acc, eq);
    }
    acc
}

fn lower_equal(
    builder: &mut FunctionBuilder,
    ctx_ptr: ClifVal,
    helpers: &mut RuntimeHelperRefs<'_>,
    fault_block: Block,
    shape: &ValueShape,
    lhs: &[ClifVal],
    rhs: &[ClifVal],
    clone_shapes: &mut Vec<ValueShape>,
) -> ClifVal {
    if !shape_has_handle_eq(shape) {
        return match shape {
            ValueShape::Float(_) => builder.ins().fcmp(FloatCC::Equal, lhs[0], rhs[0]),
            _ => lower_equal_flat(builder, lhs, rhs),
        };
    }
    match shape {
        ValueShape::Text | ValueShape::HeapText => {
            emit_text_eq_fast(builder, ctx_ptr, lhs[0], rhs[0], &[], helpers)
        }
        ValueShape::Binary => {
            let call = helpers.call_binary_eq(builder, &[ctx_ptr, lhs[0], rhs[0]]);
            builder.inst_results(call)[0]
        }
        ValueShape::Array(elem, len) if super::is_inline_array(elem, *len) => {
            let n = super::slot_count(elem).unwrap_or(1);
            let mut acc = builder.ins().iconst(types::I8, 1);
            for i in 0..*len {
                let eq = lower_equal(
                    builder,
                    ctx_ptr,
                    helpers,
                    fault_block,
                    elem,
                    &lhs[i * n..(i + 1) * n],
                    &rhs[i * n..(i + 1) * n],
                    clone_shapes,
                );
                acc = builder.ins().band(acc, eq);
            }
            acc
        }
        ValueShape::Slice(elem) => {
            let pid = if shape_has_handle_eq(elem) {
                intern_clone_shape(clone_shapes, elem)
            } else {
                u32::MAX
            };
            let pid_val = builder.ins().iconst(types::I32, i64::from(pid));
            let call = helpers.call_slice_eq(builder, &[ctx_ptr, lhs[0], lhs[1], rhs[0], rhs[1], pid_val]);
            let eq = builder.inst_results(call)[0];
            check_ctx_fault(builder, ctx_ptr, fault_block);
            eq
        }
        ValueShape::Vector(elem) | ValueShape::Array(elem, _) => {
            let pid = if shape_has_handle_eq(elem) {
                intern_clone_shape(clone_shapes, elem)
            } else {
                u32::MAX
            };
            let pid_val = builder.ins().iconst(types::I32, i64::from(pid));
            let call = helpers.call_vec_eq(builder, &[ctx_ptr, lhs[0], rhs[0], pid_val]);
            let eq = builder.inst_results(call)[0];
            check_ctx_fault(builder, ctx_ptr, fault_block);
            eq
        }
        ValueShape::Map(_) => {
            let pid = shape
                .map_parts()
                .ok()
                .filter(|(_, v)| shape_has_handle_eq(v))
                .map_or(u32::MAX, |(_, v)| intern_clone_shape(clone_shapes, v));
            let pid_val = builder.ins().iconst(types::I32, i64::from(pid));
            let call = helpers.call_map_eq(builder, &[ctx_ptr, lhs[0], rhs[0], pid_val]);
            let eq = builder.inst_results(call)[0];
            check_ctx_fault(builder, ctx_ptr, fault_block);
            eq
        }
        ValueShape::Struct { fields, .. } => {
            if super::is_json_shape(shape) {
                let call = helpers.call_json_eq(builder, &[ctx_ptr, lhs[0], rhs[0]]);
                return builder.inst_results(call)[0];
            }
            let mut acc = builder.ins().iconst(types::I8, 1);
            let mut offset = 0usize;
            for (_, field_shape) in fields {
                let n = super::slot_count(field_shape).unwrap_or(1);
                let eq = lower_equal(
                    builder,
                    ctx_ptr,
                    helpers,
                    fault_block,
                    field_shape,
                    &lhs[offset..offset + n],
                    &rhs[offset..offset + n],
                    clone_shapes,
                );
                acc = builder.ins().band(acc, eq);
                offset += n;
            }
            acc
        }
        ValueShape::Option(inner) => {
            if super::has_u64_max_niche(inner) {
                let l_none = builder.ins().icmp_imm(IntCC::Equal, lhs[0], -1);
                let r_none = builder.ins().icmp_imm(IntCC::Equal, rhs[0], -1);
                let any_none = builder.ins().bor(l_none, r_none);
                let raw_eq = builder.ins().icmp(IntCC::Equal, lhs[0], rhs[0]);
                let payload_blk = builder.create_block();
                let done_blk = builder.create_block();
                builder.append_block_param(done_blk, types::I8);
                builder.ins().brif(any_none, done_blk, &[raw_eq], payload_blk, &[]);
                builder.switch_to_block(payload_blk);
                let eq = lower_equal(builder, ctx_ptr, helpers, fault_block, inner, &lhs[..1], &rhs[..1], clone_shapes);
                builder.ins().jump(done_blk, &[eq]);
                builder.switch_to_block(done_blk);
                return builder.block_params(done_blk)[0];
            }
            let tag_eq = builder.ins().icmp(IntCC::Equal, lhs[0], rhs[0]);
            let is_some = builder.ins().icmp_imm(IntCC::Equal, lhs[0], 1);
            let check_payload = builder.ins().band(tag_eq, is_some);
            let payload_blk = builder.create_block();
            let done_blk = builder.create_block();
            builder.append_block_param(done_blk, types::I8);
            builder.ins().brif(check_payload, payload_blk, &[], done_blk, &[tag_eq]);
            builder.switch_to_block(payload_blk);
            let n = super::slot_count(inner).unwrap_or(1);
            let eq = lower_equal(builder, ctx_ptr, helpers, fault_block, inner, &lhs[1..1 + n], &rhs[1..1 + n], clone_shapes);
            builder.ins().jump(done_blk, &[eq]);
            builder.switch_to_block(done_blk);
            builder.block_params(done_blk)[0]
        }
        ValueShape::Result(ok, err) => {
            let tag_eq = builder.ins().icmp(IntCC::Equal, lhs[0], rhs[0]);
            let same_tag_blk = builder.create_block();
            let ok_blk = builder.create_block();
            let err_blk = builder.create_block();
            let done_blk = builder.create_block();
            builder.append_block_param(done_blk, types::I8);
            let zero = builder.ins().iconst(types::I8, 0);
            builder.ins().brif(tag_eq, same_tag_blk, &[], done_blk, &[zero]);
            builder.switch_to_block(same_tag_blk);
            let is_ok = builder.ins().icmp_imm(IntCC::Equal, lhs[0], 0);
            builder.ins().brif(is_ok, ok_blk, &[], err_blk, &[]);
            builder.switch_to_block(ok_blk);
            let n_ok = super::slot_count(ok).unwrap_or(1);
            let eq_ok = lower_equal(builder, ctx_ptr, helpers, fault_block, ok, &lhs[1..1 + n_ok], &rhs[1..1 + n_ok], clone_shapes);
            builder.ins().jump(done_blk, &[eq_ok]);
            builder.switch_to_block(err_blk);
            let n_err = super::slot_count(err).unwrap_or(1);
            let eq_err = lower_equal(builder, ctx_ptr, helpers, fault_block, err, &lhs[1..1 + n_err], &rhs[1..1 + n_err], clone_shapes);
            builder.ins().jump(done_blk, &[eq_err]);
            builder.switch_to_block(done_blk);
            builder.block_params(done_blk)[0]
        }
        ValueShape::Enum { variants, .. } => {
            let tag_eq = builder.ins().icmp(IntCC::Equal, lhs[0], rhs[0]);
            let done_blk = builder.create_block();
            builder.append_block_param(done_blk, types::I8);
            let zero = builder.ins().iconst(types::I8, 0);
            let one = builder.ins().iconst(types::I8, 1);
            if variants.is_empty() {
                builder.ins().jump(done_blk, &[tag_eq]);
                builder.switch_to_block(done_blk);
                return builder.block_params(done_blk)[0];
            }
            let mut next_blk = builder.create_block();
            builder.ins().brif(tag_eq, next_blk, &[], done_blk, &[zero]);
            for (idx, (_, payload)) in variants.iter().enumerate() {
                builder.switch_to_block(next_blk);
                let is_last = idx + 1 == variants.len();
                if !is_last {
                    let arm_blk = builder.create_block();
                    let fall_blk = builder.create_block();
                    let is_tag = builder.ins().icmp_imm(IntCC::Equal, lhs[0], idx as i64);
                    builder.ins().brif(is_tag, arm_blk, &[], fall_blk, &[]);
                    next_blk = fall_blk;
                    builder.switch_to_block(arm_blk);
                }
                let eq = if let Some(p) = payload {
                    if super::is_enum_cold_payload_in(variants, p) {
                        let p_layout = ShapeLayout::of(p).expect("cold enum payload layout");
                        let ptr_ty = builder.func.dfg.value_type(ctx_ptr);
                        let l_hdr = sequence_header(builder, ctx_ptr, lhs[1], OFF_VEC_HEADERS_PTR);
                        let r_hdr = sequence_header(builder, ctx_ptr, rhs[1], OFF_VEC_HEADERS_PTR);
                        let l_ptr = builder.ins().load(ptr_ty, MemFlags::trusted(), l_hdr, 0);
                        let r_ptr = builder.ins().load(ptr_ty, MemFlags::trusted(), r_hdr, 0);
                        let mut l_pay = Vec::with_capacity(p_layout.slots.len());
                        let mut r_pay = Vec::with_capacity(p_layout.slots.len());
                        for (si, &ty) in p_layout.slots.iter().enumerate() {
                            let lr = builder.ins().load(types::I64, MemFlags::trusted(), l_ptr, (si * 8) as i32);
                            let rr = builder.ins().load(types::I64, MemFlags::trusted(), r_ptr, (si * 8) as i32);
                            l_pay.push(unpack_slot_from_i64(builder, lr, ty));
                            r_pay.push(unpack_slot_from_i64(builder, rr, ty));
                        }
                        lower_equal(builder, ctx_ptr, helpers, fault_block, p, &l_pay, &r_pay, clone_shapes)
                    } else {
                        let n = super::slot_count(p).unwrap_or(1);
                        lower_equal(builder, ctx_ptr, helpers, fault_block, p, &lhs[1..1 + n], &rhs[1..1 + n], clone_shapes)
                    }
                } else {
                    one
                };
                builder.ins().jump(done_blk, &[eq]);
            }
            builder.switch_to_block(done_blk);
            builder.block_params(done_blk)[0]
        }
        _ => lower_equal_flat(builder, lhs, rhs),
    }
}

fn check_narrow_range(
    builder: &mut FunctionBuilder,
    val: ClifVal,
    kind: NarrowInt,
    fault_block: Block,
) {
    let bits = kind.bits();
    let out_of_range = if kind.signed() {
        let min = -(1i64 << (bits - 1));
        let max = (1i64 << (bits - 1)) - 1;
        let below = builder.ins().icmp_imm(IntCC::SignedLessThan, val, min);
        let above = builder.ins().icmp_imm(IntCC::SignedGreaterThan, val, max);
        builder.ins().bor(below, above)
    } else {
        let max = (1i64 << bits) - 1;
        builder.ins().icmp_imm(IntCC::UnsignedGreaterThan, val, max)
    };
    trap_if(builder, out_of_range, fault_block, FAULT_ARITHMETIC);
}

fn lower_unary(
    builder: &mut FunctionBuilder,
    op: Unary,
    shape: &ValueShape,
    v: ClifVal,
    fault_block: Block,
) -> Result<ClifVal, String> {
    match (op, shape) {
        (Unary::Neg, ValueShape::I64) => {
            let is_min = builder.ins().icmp_imm(IntCC::Equal, v, i64::MIN);
            trap_if(builder, is_min, fault_block, FAULT_ARITHMETIC);
            Ok(builder.ins().ineg(v))
        }
        (Unary::Neg, ValueShape::Narrow(kind)) if kind.signed() => {
            let neg = builder.ins().ineg(v);
            check_narrow_range(builder, neg, *kind, fault_block);
            Ok(neg)
        }
        (Unary::Neg, ValueShape::Float(_)) => Ok(builder.ins().fneg(v)),
        (Unary::Not, ValueShape::Bool) => Ok(builder.ins().bxor_imm(v, 1)),
        (Unary::BitNot, ValueShape::I64 | ValueShape::U64) => Ok(builder.ins().bnot(v)),
        (Unary::BitNot, ValueShape::Narrow(kind)) => {
            let inv = builder.ins().bnot(v);
            if kind.signed() {
                Ok(inv)
            } else {
                let mask = (1i64 << kind.bits()) - 1;
                Ok(builder.ins().band_imm(inv, mask))
            }
        }
        (Unary::IntCast | Unary::ToU64Bits, ValueShape::I64 | ValueShape::U64 | ValueShape::Narrow(_)) => Ok(v),
        _ => Err(format!("unsupported unary op {op:?} on {shape:?}")),
    }
}

fn lower_binary(
    builder: &mut FunctionBuilder,
    op: Binary,
    shape: &ValueShape,
    lhs: ClifVal,
    rhs: ClifVal,
    rhs_const: Option<u64>,
    fault_block: Block,
    helpers: &mut RuntimeHelperRefs<'_>,
) -> Result<ClifVal, String> {
    match shape {
        ValueShape::I64 => lower_int_binary(builder, op, true, lhs, rhs, rhs_const, fault_block),
        ValueShape::U64 => lower_int_binary(builder, op, false, lhs, rhs, rhs_const, fault_block),
        ValueShape::Narrow(kind) => lower_narrow_binary(builder, op, *kind, lhs, rhs, fault_block),
        ValueShape::Float(kind) => lower_float_binary(builder, op, *kind, lhs, rhs, helpers),
        ValueShape::Char => {
            let cc = match op {
                Binary::Less => IntCC::UnsignedLessThan,
                Binary::LessEqual => IntCC::UnsignedLessThanOrEqual,
                Binary::Greater => IntCC::UnsignedGreaterThan,
                Binary::GreaterEqual => IntCC::UnsignedGreaterThanOrEqual,
                Binary::NotEqual => IntCC::NotEqual,
                _ => return Err(format!("unsupported char binary op {op:?}")),
            };
            Ok(builder.ins().icmp(cc, lhs, rhs))
        }
        ValueShape::Bool | ValueShape::Atom if op == Binary::NotEqual => {
            Ok(builder.ins().icmp(IntCC::NotEqual, lhs, rhs))
        }
        _ => Err(format!("unsupported binary shape {shape:?}")),
    }
}

pub(crate) fn lower_narrow_binary(
    builder: &mut FunctionBuilder,
    op: Binary,
    kind: NarrowInt,
    lhs: ClifVal,
    rhs: ClifVal,
    fault_block: Block,
) -> Result<ClifVal, String> {
    let signed = kind.signed();
    let bits = kind.bits();
    match op {
        Binary::Add => {
            let res = builder.ins().iadd(lhs, rhs);
            check_narrow_range(builder, res, kind, fault_block);
            Ok(res)
        }
        Binary::Subtract => {
            let res = builder.ins().isub(lhs, rhs);
            check_narrow_range(builder, res, kind, fault_block);
            Ok(res)
        }
        Binary::Multiply => {
            // Even u32::MAX * u32::MAX fits in u64 (and i32::MIN * i32::MIN fits in i64).
            let res = builder.ins().imul(lhs, rhs);
            check_narrow_range(builder, res, kind, fault_block);
            Ok(res)
        }
        Binary::Divide | Binary::Remainder => {
            let is_zero = builder.ins().icmp_imm(IntCC::Equal, rhs, 0);
            if signed {
                let min = -(1i64 << (bits - 1));
                let is_min = builder.ins().icmp_imm(IntCC::Equal, lhs, min);
                let is_neg1 = builder.ins().icmp_imm(IntCC::Equal, rhs, -1);
                let min_div_neg1 = builder.ins().band(is_min, is_neg1);
                let bad = builder.ins().bor(is_zero, min_div_neg1);
                trap_if(builder, bad, fault_block, FAULT_ARITHMETIC);
                if op == Binary::Divide {
                    Ok(builder.ins().sdiv(lhs, rhs))
                } else {
                    Ok(builder.ins().srem(lhs, rhs))
                }
            } else {
                trap_if(builder, is_zero, fault_block, FAULT_ARITHMETIC);
                if op == Binary::Divide {
                    Ok(builder.ins().udiv(lhs, rhs))
                } else {
                    Ok(builder.ins().urem(lhs, rhs))
                }
            }
        }
        Binary::Bits(Bitwise::And) => Ok(builder.ins().band(lhs, rhs)),
        Binary::Bits(Bitwise::Xor) => Ok(builder.ins().bxor(lhs, rhs)),
        Binary::Bits(Bitwise::Or) => Ok(builder.ins().bor(lhs, rhs)),
        Binary::Bits(Bitwise::Left) => {
            let bad = builder.ins().icmp_imm(IntCC::UnsignedGreaterThanOrEqual, rhs, i64::from(bits));
            trap_if(builder, bad, fault_block, FAULT_ARITHMETIC);
            let shifted = builder.ins().ishl(lhs, rhs);
            if signed {
                let pad = i64::from(64 - bits);
                let up = builder.ins().ishl_imm(shifted, pad);
                Ok(builder.ins().sshr_imm(up, pad))
            } else {
                let mask = (1i64 << bits) - 1;
                Ok(builder.ins().band_imm(shifted, mask))
            }
        }
        Binary::Bits(Bitwise::Right) => {
            let bad = builder.ins().icmp_imm(IntCC::UnsignedGreaterThanOrEqual, rhs, i64::from(bits));
            trap_if(builder, bad, fault_block, FAULT_ARITHMETIC);
            if signed {
                Ok(builder.ins().sshr(lhs, rhs))
            } else {
                Ok(builder.ins().ushr(lhs, rhs))
            }
        }
        Binary::Less | Binary::LessEqual | Binary::Greater | Binary::GreaterEqual | Binary::NotEqual => {
            lower_int_binary(builder, op, signed, lhs, rhs, None, fault_block)
        }
    }
}

/// Granlund-Montgomery / Hacker's Delight 64-bit unsigned division by a constant `d > 1`
/// that is not a power of two. Exact for every `x` in `0..=u64::MAX`.
enum UnsignedDivMagic {
    /// `q = umulhi(x, multiplier) >> shift`
    Simple { multiplier: u64, shift: u32 },
    /// `t = umulhi(x, multiplier); q = (((x - t) >> 1) + t) >> shift`
    Add { multiplier: u64, shift: u32 },
}

fn unsigned_div_magic(d: u64) -> UnsignedDivMagic {
    debug_assert!(d > 1 && !d.is_power_of_two());
    let p = 63 - d.leading_zeros();
    let d128 = u128::from(d);
    let pow = 1u128 << (64 + p);
    let q = pow / d128;
    let r = pow % d128;
    let m = q + 1;
    let err = d128 - r;
    if m < (1u128 << 64)
        && err
            .checked_mul(u128::from(u64::MAX))
            .is_some_and(|prod| prod < pow)
    {
        return UnsignedDivMagic::Simple {
            multiplier: m as u64,
            shift: p,
        };
    }
    let mut q_hi = q * 2;
    let r_hi = r * 2;
    if r_hi >= d128 {
        q_hi += 1;
    }
    let m_prime = (q_hi + 1 - (1u128 << 64)) as u64;
    UnsignedDivMagic::Add {
        multiplier: m_prime,
        shift: p,
    }
}

/// Exact divisibility test for `u64`: `lhs % d == 0` (or `!= 0` when `negate`).
/// Uses the modular multiplicative inverse of the odd part of `d`:
/// for `d = 2^tz * odd`, `lhs % d == 0` iff `(lhs.wrapping_mul(odd_inv)).rotate_right(tz) <= u64::MAX / d`.
/// Compiles to 2–3 instructions (`imul`, optional `rotr`, `cmp`) without `umulhi` / `RAX:RDX` clobber.
pub(super) fn lower_const_u64_divisible(
    builder: &mut FunctionBuilder,
    lhs: ClifVal,
    d: u64,
    negate: bool,
) -> ClifVal {
    debug_assert!(d > 0);
    if d == 1 {
        return builder.ins().iconst(types::I8, i64::from(!negate));
    }
    if d.is_power_of_two() {
        let masked = builder.ins().band_imm(lhs, (d - 1) as i64);
        let cc = if negate { IntCC::NotEqual } else { IntCC::Equal };
        return builder.ins().icmp_imm(cc, masked, 0);
    }
    let tz = d.trailing_zeros();
    let odd = d >> tz;
    let mut inv = odd;
    for _ in 0..5 {
        inv = inv.wrapping_mul(2u64.wrapping_sub(odd.wrapping_mul(inv)));
    }
    debug_assert_eq!(odd.wrapping_mul(inv), 1);
    let thresh = u64::MAX / d;
    let inv_v = builder.ins().iconst(types::I64, inv as i64);
    let prod = builder.ins().imul(lhs, inv_v);
    let rotated = if tz == 0 {
        prod
    } else {
        builder.ins().rotr_imm(prod, i64::from(tz))
    };
    let thresh_v = builder.ins().iconst(types::I64, thresh as i64);
    let cc = if negate {
        IntCC::UnsignedGreaterThan
    } else {
        IntCC::UnsignedLessThanOrEqual
    };
    builder.ins().icmp(cc, rotated, thresh_v)
}

pub(super) fn lower_unchecked_u64_div_rem(
    builder: &mut FunctionBuilder,
    op: Binary,
    lhs: ClifVal,
    rhs: ClifVal,
    rhs_const: Option<u64>,
) -> ClifVal {
    if let Some(d) = rhs_const.filter(|&d| d > 0) {
        if d == 1 {
            return if op == Binary::Divide {
                lhs
            } else {
                builder.ins().iconst(types::I64, 0)
            };
        }
        if d.is_power_of_two() {
            return if op == Binary::Divide {
                builder.ins().ushr_imm(lhs, i64::from(d.trailing_zeros()))
            } else {
                builder.ins().band_imm(lhs, (d - 1) as i64)
            };
        }
        let q = lower_const_udiv(builder, lhs, d);
        return if op == Binary::Divide {
            q
        } else {
            let prod = if d > 2 && (d - 1).is_power_of_two() && (d - 1).trailing_zeros() <= 16 {
                let s = builder.ins().ishl_imm(q, (d - 1).trailing_zeros() as i64);
                builder.ins().iadd(q, s)
            } else if d > 3 && (d + 1).is_power_of_two() && (d + 1).trailing_zeros() <= 16 {
                let s = builder.ins().ishl_imm(q, (d + 1).trailing_zeros() as i64);
                builder.ins().isub(s, q)
            } else {
                builder.ins().imul_imm(q, d as i64)
            };
            builder.ins().isub(lhs, prod)
        };
    }
    // Fast path: when both operands fit in u32, 32-bit udiv/urem is 2-3x faster on x86-64.
    let both = builder.ins().bor(lhs, rhs);
    let hi = builder.ins().ushr_imm(both, 32);
    let fits_u32 = builder.ins().icmp_imm(IntCC::Equal, hi, 0);
    let fast32 = builder.create_block();
    let slow64 = builder.create_block();
    let done = builder.create_block();
    builder.append_block_param(done, types::I64);
    builder.set_cold_block(slow64);
    builder.ins().brif(fits_u32, fast32, &[], slow64, &[]);

    builder.switch_to_block(fast32);
    builder.seal_block(fast32);
    let lhs32 = builder.ins().ireduce(types::I32, lhs);
    let rhs32 = builder.ins().ireduce(types::I32, rhs);
    let res32 = if op == Binary::Divide {
        builder.ins().udiv(lhs32, rhs32)
    } else {
        builder.ins().urem(lhs32, rhs32)
    };
    let res32_ext = builder.ins().uextend(types::I64, res32);
    builder.ins().jump(done, &[res32_ext]);

    builder.switch_to_block(slow64);
    builder.seal_block(slow64);
    let res64 = if op == Binary::Divide {
        builder.ins().udiv(lhs, rhs)
    } else {
        builder.ins().urem(lhs, rhs)
    };
    builder.ins().jump(done, &[res64]);

    builder.switch_to_block(done);
    builder.seal_block(done);
    builder.block_params(done)[0]
}

/// Computes the multiplicative inverse of an odd `u64` modulo `2^64`.
fn mod_inverse_odd_u64(d_odd: u64) -> u64 {
    debug_assert!(d_odd & 1 == 1);
    let mut inv = d_odd;
    for _ in 0..5 {
        inv = inv.wrapping_mul(2u64.wrapping_sub(d_odd.wrapping_mul(inv)));
    }
    inv
}

/// Exact constant divisibility test (`lhs % d == 0`, or `!= 0` when `invert` is true)
/// for any `d > 1`, using Granlund-Montgomery modular inverse (`2..=3` ALU instructions).
pub(super) fn lower_u64_divisible_by_const(
    builder: &mut FunctionBuilder,
    lhs: ClifVal,
    d: u64,
    invert: bool,
) -> ClifVal {
    debug_assert!(d > 1);
    if d.is_power_of_two() {
        let rem = builder.ins().band_imm(lhs, (d - 1) as i64);
        let cc = if invert { IntCC::NotEqual } else { IntCC::Equal };
        return builder.ins().icmp_imm(cc, rem, 0);
    }
    let k = d.trailing_zeros();
    let d_odd = d >> k;
    let inv = mod_inverse_odd_u64(d_odd);
    let max_q = u64::MAX / d;
    let prod = builder.ins().imul_imm(lhs, inv as i64);
    let val = if k == 0 {
        prod
    } else {
        builder.ins().rotr_imm(prod, i64::from(k))
    };
    let cc = if invert {
        IntCC::UnsignedGreaterThan
    } else {
        IntCC::UnsignedLessThanOrEqual
    };
    builder.ins().icmp_imm(cc, val, max_q as i64)
}

fn lower_const_udiv(builder: &mut FunctionBuilder, lhs: ClifVal, d: u64) -> ClifVal {
    match unsigned_div_magic(d) {
        UnsignedDivMagic::Simple { multiplier, shift } => {
            let m = builder.ins().iconst(types::I64, multiplier as i64);
            let hi = builder.ins().umulhi(lhs, m);
            if shift == 0 {
                hi
            } else {
                builder.ins().ushr_imm(hi, i64::from(shift))
            }
        }
        UnsignedDivMagic::Add { multiplier, shift } => {
            let m = builder.ins().iconst(types::I64, multiplier as i64);
            let t = builder.ins().umulhi(lhs, m);
            let diff = builder.ins().isub(lhs, t);
            let half = builder.ins().ushr_imm(diff, 1);
            let sum = builder.ins().iadd(half, t);
            if shift == 0 {
                sum
            } else {
                builder.ins().ushr_imm(sum, i64::from(shift))
            }
        }
    }
}

pub(crate) fn lower_int_binary(
    builder: &mut FunctionBuilder,
    op: Binary,
    signed: bool,
    lhs: ClifVal,
    rhs: ClifVal,
    rhs_const: Option<u64>,
    fault_block: Block,
) -> Result<ClifVal, String> {
    match op {
        Binary::Add => {
            let (res, ovf) = if signed {
                builder.ins().sadd_overflow(lhs, rhs)
            } else {
                builder.ins().uadd_overflow(lhs, rhs)
            };
            trap_if(builder, ovf, fault_block, FAULT_ARITHMETIC);
            Ok(res)
        }
        Binary::Subtract => {
            let (res, ovf) = if signed {
                builder.ins().ssub_overflow(lhs, rhs)
            } else {
                builder.ins().usub_overflow(lhs, rhs)
            };
            trap_if(builder, ovf, fault_block, FAULT_ARITHMETIC);
            Ok(res)
        }
        Binary::Multiply => {
            let (res, ovf) = if signed {
                builder.ins().smul_overflow(lhs, rhs)
            } else {
                builder.ins().umul_overflow(lhs, rhs)
            };
            trap_if(builder, ovf, fault_block, FAULT_ARITHMETIC);
            Ok(res)
        }
        Binary::Divide | Binary::Remainder => {
            if !signed {
                if let Some(d) = rhs_const.filter(|&d| d > 0) {
                    if d.is_power_of_two() {
                        return Ok(if op == Binary::Divide {
                            builder.ins().ushr_imm(lhs, i64::from(d.trailing_zeros()))
                        } else {
                            builder.ins().band_imm(lhs, (d - 1) as i64)
                        });
                    }
                    if d == 1 {
                        return Ok(if op == Binary::Divide {
                            lhs
                        } else {
                            builder.ins().iconst(types::I64, 0)
                        });
                    }
                    let q = lower_const_udiv(builder, lhs, d);
                    return Ok(if op == Binary::Divide {
                        q
                    } else {
                        let prod = builder.ins().imul_imm(q, d as i64);
                        builder.ins().isub(lhs, prod)
                    });
                }
                let is_zero = builder.ins().icmp_imm(IntCC::Equal, rhs, 0);
                trap_if(builder, is_zero, fault_block, FAULT_ARITHMETIC);
                Ok(lower_unchecked_u64_div_rem(builder, op, lhs, rhs, None))
            } else {
                if let Some(bits) = rhs_const {
                    let d = bits as i64;
                    if d != 0 && d != -1 {
                        return Ok(if op == Binary::Divide {
                            builder.ins().sdiv(lhs, rhs)
                        } else {
                            builder.ins().srem(lhs, rhs)
                        });
                    }
                }
                let is_zero = builder.ins().icmp_imm(IntCC::Equal, rhs, 0);
                let is_min = builder.ins().icmp_imm(IntCC::Equal, lhs, i64::MIN);
                let is_neg1 = builder.ins().icmp_imm(IntCC::Equal, rhs, -1);
                let min_div_neg1 = builder.ins().band(is_min, is_neg1);
                let bad = builder.ins().bor(is_zero, min_div_neg1);
                trap_if(builder, bad, fault_block, FAULT_ARITHMETIC);
                if op == Binary::Divide {
                    Ok(builder.ins().sdiv(lhs, rhs))
                } else {
                    Ok(builder.ins().srem(lhs, rhs))
                }
            }
        }
        Binary::Bits(Bitwise::And) => Ok(builder.ins().band(lhs, rhs)),
        Binary::Bits(Bitwise::Xor) => Ok(builder.ins().bxor(lhs, rhs)),
        Binary::Bits(Bitwise::Or) => Ok(builder.ins().bor(lhs, rhs)),
        Binary::Bits(Bitwise::Left) => {
            if let Some(s) = rhs_const.filter(|&s| s < 64) {
                return Ok(builder.ins().ishl_imm(lhs, s as i64));
            }
            // Checked shift: rhs as unsigned must be < 64 (rejects negative i64 and >= 64).
            let bad = builder.ins().icmp_imm(IntCC::UnsignedGreaterThanOrEqual, rhs, 64);
            trap_if(builder, bad, fault_block, FAULT_ARITHMETIC);
            Ok(builder.ins().ishl(lhs, rhs))
        }
        Binary::Bits(Bitwise::Right) => {
            if let Some(s) = rhs_const.filter(|&s| s < 64) {
                return Ok(if signed {
                    builder.ins().sshr_imm(lhs, s as i64)
                } else {
                    builder.ins().ushr_imm(lhs, s as i64)
                });
            }
            let bad = builder.ins().icmp_imm(IntCC::UnsignedGreaterThanOrEqual, rhs, 64);
            trap_if(builder, bad, fault_block, FAULT_ARITHMETIC);
            if signed {
                Ok(builder.ins().sshr(lhs, rhs))
            } else {
                Ok(builder.ins().ushr(lhs, rhs))
            }
        }
        Binary::Less => Ok(builder.ins().icmp(
            if signed { IntCC::SignedLessThan } else { IntCC::UnsignedLessThan },
            lhs,
            rhs,
        )),
        Binary::LessEqual => Ok(builder.ins().icmp(
            if signed { IntCC::SignedLessThanOrEqual } else { IntCC::UnsignedLessThanOrEqual },
            lhs,
            rhs,
        )),
        Binary::Greater => Ok(builder.ins().icmp(
            if signed { IntCC::SignedGreaterThan } else { IntCC::UnsignedGreaterThan },
            lhs,
            rhs,
        )),
        Binary::GreaterEqual => Ok(builder.ins().icmp(
            if signed { IntCC::SignedGreaterThanOrEqual } else { IntCC::UnsignedGreaterThanOrEqual },
            lhs,
            rhs,
        )),
        Binary::NotEqual => Ok(builder.ins().icmp(IntCC::NotEqual, lhs, rhs)),
    }
}

fn lower_float_binary(
    builder: &mut FunctionBuilder,
    op: Binary,
    kind: FloatKind,
    lhs: ClifVal,
    rhs: ClifVal,
    helpers: &mut RuntimeHelperRefs<'_>,
) -> Result<ClifVal, String> {
    match op {
        Binary::Add => Ok(builder.ins().fadd(lhs, rhs)),
        Binary::Subtract => Ok(builder.ins().fsub(lhs, rhs)),
        Binary::Multiply => Ok(builder.ins().fmul(lhs, rhs)),
        Binary::Divide => Ok(builder.ins().fdiv(lhs, rhs)),
        Binary::Remainder => {
            let callee = match kind {
                FloatKind::F32 => helpers.frem_f32(builder.func),
                FloatKind::F64 => helpers.frem_f64(builder.func),
            };
            let call = builder.ins().call(callee, &[lhs, rhs]);
            Ok(builder.inst_results(call)[0])
        }
        Binary::Less => Ok(builder.ins().fcmp(FloatCC::LessThan, lhs, rhs)),
        Binary::LessEqual => Ok(builder.ins().fcmp(FloatCC::LessThanOrEqual, lhs, rhs)),
        Binary::Greater => Ok(builder.ins().fcmp(FloatCC::GreaterThan, lhs, rhs)),
        Binary::GreaterEqual => Ok(builder.ins().fcmp(FloatCC::GreaterThanOrEqual, lhs, rhs)),
        Binary::NotEqual => Ok(builder.ins().fcmp(FloatCC::NotEqual, lhs, rhs)),
        Binary::Bits(_) => Err("bitwise op on float".into()),
    }
}

fn call_wide_helper(
    builder: &mut FunctionBuilder,
    wide_op: FuncRef,
    ctx_ptr: ClifVal,
    op_code: u32,
    a: &[ClifVal],
    b: &[ClifVal],
    fault_block: Block,
) -> (ClifVal, ClifVal) {
    let code = builder.ins().iconst(types::I32, i64::from(op_code));
    let call = builder.ins().call(wide_op, &[ctx_ptr, code, a[0], a[1], b[0], b[1]]);
    let st = builder.inst_results(call)[0];
    let failed = builder.ins().icmp_imm(IntCC::NotEqual, st, 0);
    trap_if(builder, failed, fault_block, FAULT_ARITHMETIC);
    let lo = builder.ins().load(types::I64, MemFlags::trusted(), ctx_ptr, OFF_WIDE_TMP);
    let hi = builder.ins().load(types::I64, MemFlags::trusted(), ctx_ptr, OFF_WIDE_TMP + 8);
    (lo, hi)
}

fn lower_wide_unary(
    builder: &mut FunctionBuilder,
    op: Unary,
    kind: WideInt,
    v: &[ClifVal],
    ctx_ptr: ClifVal,
    fault_block: Block,
    wide_op: FuncRef,
) -> Result<Vec<ClifVal>, String> {
    match (op, kind) {
        (Unary::BitNot, _) => Ok(vec![builder.ins().bnot(v[0]), builder.ins().bnot(v[1])]),
        (Unary::Neg, WideInt::I128) => {
            let zero = builder.ins().iconst(types::I64, 0);
            let (lo, hi) = call_wide_helper(
                builder,
                wide_op,
                ctx_ptr,
                WIDE_OP_NEG | WIDE_OP_SIGNED_FLAG,
                v,
                &[zero, zero],
                fault_block,
            );
            Ok(vec![lo, hi])
        }
        _ => Err(format!("unsupported wide unary op {op:?} on {kind:?}")),
    }
}

fn lower_wide_binary(
    builder: &mut FunctionBuilder,
    op: Binary,
    kind: WideInt,
    lhs: &[ClifVal],
    rhs: &[ClifVal],
    ctx_ptr: ClifVal,
    fault_block: Block,
    wide_op: FuncRef,
) -> Result<Vec<ClifVal>, String> {
    match op {
        Binary::Bits(Bitwise::And) => {
            return Ok(vec![
                builder.ins().band(lhs[0], rhs[0]),
                builder.ins().band(lhs[1], rhs[1]),
            ]);
        }
        Binary::Bits(Bitwise::Xor) => {
            return Ok(vec![
                builder.ins().bxor(lhs[0], rhs[0]),
                builder.ins().bxor(lhs[1], rhs[1]),
            ]);
        }
        Binary::Bits(Bitwise::Or) => {
            return Ok(vec![
                builder.ins().bor(lhs[0], rhs[0]),
                builder.ins().bor(lhs[1], rhs[1]),
            ]);
        }
        _ => {}
    }
    let sign_flag = if kind == WideInt::I128 { WIDE_OP_SIGNED_FLAG } else { 0 };
    let (code, returns_bool) = match op {
        Binary::Add => (WIDE_OP_ADD, false),
        Binary::Subtract => (WIDE_OP_SUB, false),
        Binary::Multiply => (WIDE_OP_MUL, false),
        Binary::Divide => (WIDE_OP_DIV, false),
        Binary::Remainder => (WIDE_OP_REM, false),
        Binary::Bits(Bitwise::Left) => (WIDE_OP_SHL, false),
        Binary::Bits(Bitwise::Right) => (WIDE_OP_SHR, false),
        Binary::Less => (WIDE_OP_LT, true),
        Binary::LessEqual => (WIDE_OP_LE, true),
        Binary::Greater => (WIDE_OP_GT, true),
        Binary::GreaterEqual => (WIDE_OP_GE, true),
        Binary::NotEqual => (WIDE_OP_NE, true),
        Binary::Bits(_) => unreachable!(),
    };
    let (lo, hi) = call_wide_helper(builder, wide_op, ctx_ptr, code | sign_flag, lhs, rhs, fault_block);
    if returns_bool {
        Ok(vec![builder.ins().ireduce(types::I8, lo)])
    } else {
        Ok(vec![lo, hi])
    }
}

fn emit_text_clone_fast(
    builder: &mut FunctionBuilder,
    ctx_ptr: ClifVal,
    src: ClifVal,
    fault_block: Block,
    helpers: &mut RuntimeHelperRefs<'_>,
) -> ClifVal {
    // Const texts (bit 63) and borrowed entry texts (bit 62) are immutable: clone is identity.
    let top2 = builder.ins().ushr_imm(src, 62);
    let is_immutable = builder.ins().icmp_imm(IntCC::NotEqual, top2, 0);
    let slow_blk = builder.create_block();
    let done_blk = builder.create_block();
    builder.set_cold_block(slow_blk);
    builder.append_block_param(done_blk, types::I64);
    builder.ins().brif(is_immutable, done_blk, &[src], slow_blk, &[]);
    builder.switch_to_block(slow_blk);
    builder.seal_block(slow_blk);
    let call = helpers.call_text_clone(builder, &[ctx_ptr, src]);
    let h = builder.inst_results(call)[0];
    check_ctx_fault(builder, ctx_ptr, fault_block);
    builder.ins().jump(done_blk, &[h]);
    builder.switch_to_block(done_blk);
    builder.seal_block(done_blk);
    builder.block_params(done_blk)[0]
}

fn const_text_literal<'a>(
    builder: &FunctionBuilder,
    val: ClifVal,
    const_texts: &'a [String],
) -> Option<&'a [u8]> {
    if let ValueDef::Result(inst, 0) = builder.func.dfg.value_def(val) {
        if let InstructionData::UnaryImm { opcode: Opcode::Iconst, imm } = builder.func.dfg.insts[inst] {
            let bits = imm.bits() as u64;
            if (bits & CONST_TEXT_TAG) != 0 {
                let idx = (bits & !CONST_TEXT_TAG) as usize;
                return const_texts.get(idx).map(String::as_bytes);
            }
        }
    }
    None
}

fn emit_inline_bytes_eq(builder: &mut FunctionBuilder, ptr: ClifVal, lit: &[u8]) -> ClifVal {
    let n = lit.len();
    match n {
        0 => builder.ins().iconst(types::I8, 1),
        1 => {
            let b = builder.ins().load(types::I8, MemFlags::trusted(), ptr, 0);
            builder.ins().icmp_imm(IntCC::Equal, b, i64::from(lit[0]))
        }
        2 => {
            let w = builder.ins().load(types::I16, MemFlags::trusted(), ptr, 0);
            let c = u16::from_ne_bytes([lit[0], lit[1]]);
            builder.ins().icmp_imm(IntCC::Equal, w, i64::from(c))
        }
        3 => {
            let w0 = builder.ins().load(types::I16, MemFlags::trusted(), ptr, 0);
            let c0 = u16::from_ne_bytes([lit[0], lit[1]]);
            let e0 = builder.ins().icmp_imm(IntCC::Equal, w0, i64::from(c0));
            let b2 = builder.ins().load(types::I8, MemFlags::trusted(), ptr, 2);
            let e1 = builder.ins().icmp_imm(IntCC::Equal, b2, i64::from(lit[2]));
            builder.ins().band(e0, e1)
        }
        4 => {
            let w = builder.ins().load(types::I32, MemFlags::trusted(), ptr, 0);
            let c = u32::from_ne_bytes(lit[0..4].try_into().unwrap());
            builder.ins().icmp_imm(IntCC::Equal, w, i64::from(c))
        }
        5..=7 => {
            let w0 = builder.ins().load(types::I32, MemFlags::trusted(), ptr, 0);
            let w1 = builder.ins().load(types::I32, MemFlags::trusted(), ptr, (n - 4) as i32);
            let c0 = builder.ins().iconst(types::I32, i64::from(u32::from_ne_bytes(lit[0..4].try_into().unwrap())));
            let c1 = builder.ins().iconst(types::I32, i64::from(u32::from_ne_bytes(lit[n - 4..n].try_into().unwrap())));
            let d0 = builder.ins().bxor(w0, c0);
            let d1 = builder.ins().bxor(w1, c1);
            let diff = builder.ins().bor(d0, d1);
            builder.ins().icmp_imm(IntCC::Equal, diff, 0)
        }
        8 => {
            let w = builder.ins().load(types::I64, MemFlags::trusted(), ptr, 0);
            let c = builder.ins().iconst(types::I64, u64::from_ne_bytes(lit[0..8].try_into().unwrap()) as i64);
            builder.ins().icmp(IntCC::Equal, w, c)
        }
        9..=16 => {
            let w0 = builder.ins().load(types::I64, MemFlags::trusted(), ptr, 0);
            let w1 = builder.ins().load(types::I64, MemFlags::trusted(), ptr, (n - 8) as i32);
            let c0 = builder.ins().iconst(types::I64, u64::from_ne_bytes(lit[0..8].try_into().unwrap()) as i64);
            let c1 = builder.ins().iconst(types::I64, u64::from_ne_bytes(lit[n - 8..n].try_into().unwrap()) as i64);
            let d0 = builder.ins().bxor(w0, c0);
            let d1 = builder.ins().bxor(w1, c1);
            let diff = builder.ins().bor(d0, d1);
            builder.ins().icmp_imm(IntCC::Equal, diff, 0)
        }
        17..=24 => {
            let w0 = builder.ins().load(types::I64, MemFlags::trusted(), ptr, 0);
            let w1 = builder.ins().load(types::I64, MemFlags::trusted(), ptr, 8);
            let w2 = builder.ins().load(types::I64, MemFlags::trusted(), ptr, (n - 8) as i32);
            let c0 = builder.ins().iconst(types::I64, u64::from_ne_bytes(lit[0..8].try_into().unwrap()) as i64);
            let c1 = builder.ins().iconst(types::I64, u64::from_ne_bytes(lit[8..16].try_into().unwrap()) as i64);
            let c2 = builder.ins().iconst(types::I64, u64::from_ne_bytes(lit[n - 8..n].try_into().unwrap()) as i64);
            let d0 = builder.ins().bxor(w0, c0);
            let d1 = builder.ins().bxor(w1, c1);
            let d2 = builder.ins().bxor(w2, c2);
            let d01 = builder.ins().bor(d0, d1);
            let diff = builder.ins().bor(d01, d2);
            builder.ins().icmp_imm(IntCC::Equal, diff, 0)
        }
        _ => unreachable!("lit.len() <= 24 checked by caller"),
    }
}

fn emit_text_eq_fast(
    builder: &mut FunctionBuilder,
    ctx_ptr: ClifVal,
    lhs: ClifVal,
    rhs: ClifVal,
    const_texts: &[String],
    helpers: &mut RuntimeHelperRefs<'_>,
) -> ClifVal {
    // Const texts are globally deduplicated per CompiledProgram:
    // if both handles have CONST_TEXT_TAG (bit 63 set), handle equality == string equality.
    // Identical live handles are also always equal.
    let same = builder.ins().icmp(IntCC::Equal, lhs, rhs);
    let both_bits = builder.ins().band(lhs, rhs);
    let both_const = builder.ins().icmp_imm(IntCC::SignedLessThan, both_bits, 0);
    let fast = builder.ins().bor(same, both_const);

    // Inline zero-C-call fast path when comparing a borrowed message text against a short const literal.
    let borrowed_lit = if let Some(lit) = const_text_literal(builder, rhs, const_texts).filter(|b| b.len() <= 24) {
        Some((lhs, lit))
    } else {
        const_text_literal(builder, lhs, const_texts)
            .filter(|b| b.len() <= 24)
            .map(|lit| (rhs, lit))
    };

    let done_blk = builder.create_block();
    builder.append_block_param(done_blk, types::I8);
    let slow_blk = builder.create_block();
    builder.set_cold_block(slow_blk);

    if let Some((other, lit)) = borrowed_lit {
        let check_borrowed_blk = builder.create_block();
        let cmp_len_blk = builder.create_block();
        let cmp_bytes_blk = builder.create_block();
        builder.ins().brif(fast, done_blk, &[same], check_borrowed_blk, &[]);

        builder.switch_to_block(check_borrowed_blk);
        builder.seal_block(check_borrowed_blk);
        let tag_bits = builder.ins().ushr_imm(other, 62);
        let is_borrowed = builder.ins().icmp_imm(IntCC::Equal, tag_bits, 1);
        let tag_mask = builder.ins().iconst(types::I64, BORROWED_TEXT_TAG as i64);
        let idx = builder.ins().bxor(other, tag_mask);
        let blen = builder.ins().load(types::I64, MemFlags::trusted(), ctx_ptr, OFF_BORROWED_TEXTS_LEN);
        let in_bounds = builder.ins().icmp(IntCC::UnsignedLessThan, idx, blen);
        let ok = builder.ins().band(is_borrowed, in_bounds);
        builder.ins().brif(ok, cmp_len_blk, &[], slow_blk, &[]);

        builder.switch_to_block(cmp_len_blk);
        builder.seal_block(cmp_len_blk);
        let ptr_ty = builder.func.dfg.value_type(ctx_ptr);
        let base_off = builder.ins().iadd_imm(ctx_ptr, i64::from(OFF_BORROWED_TEXTS));
        let entry_off = builder.ins().ishl_imm(idx, 4);
        let entry_addr = builder.ins().iadd(base_off, entry_off);
        let str_len = builder.ins().load(types::I64, MemFlags::trusted(), entry_addr, 8);
        let len_eq = builder.ins().icmp_imm(IntCC::Equal, str_len, lit.len() as i64);
        let zero8 = builder.ins().iconst(types::I8, 0);
        builder.ins().brif(len_eq, cmp_bytes_blk, &[], done_blk, &[zero8]);

        builder.switch_to_block(cmp_bytes_blk);
        builder.seal_block(cmp_bytes_blk);
        let str_ptr = builder.ins().load(ptr_ty, MemFlags::trusted(), entry_addr, 0);
        let eq = emit_inline_bytes_eq(builder, str_ptr, lit);
        builder.ins().jump(done_blk, &[eq]);
    } else {
        builder.ins().brif(fast, done_blk, &[same], slow_blk, &[]);
    }

    builder.switch_to_block(slow_blk);
    builder.seal_block(slow_blk);
    let call = helpers.call_text_eq(builder, &[ctx_ptr, lhs, rhs]);
    let eq = builder.inst_results(call)[0];
    builder.ins().jump(done_blk, &[eq]);
    builder.switch_to_block(done_blk);
    builder.seal_block(done_blk);
    builder.block_params(done_blk)[0]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn u64_divisible_by_const_is_exact() {
        let divisors = [
            3u64, 5, 6, 7, 9, 10, 12, 13, 17, 24, 100, 257, 65521,
            (1u64 << 31) - 1, (1u64 << 32) + 1, u64::MAX - 1, u64::MAX,
        ];
        for d in divisors {
            let k = d.trailing_zeros();
            let d_odd = d >> k;
            let inv = mod_inverse_odd_u64(d_odd);
            let max_q = u64::MAX / d;
            let check = |x: u64| {
                let prod = x.wrapping_mul(inv);
                let val = if k == 0 { prod } else { prod.rotate_right(k) };
                val <= max_q
            };
            for x in [
                0, 1, 2, d.saturating_sub(2), d.saturating_sub(1), d, d.saturating_add(1),
                d.saturating_mul(2).saturating_sub(1), d.saturating_mul(2), d.saturating_mul(2).saturating_add(1),
                d.saturating_mul(3), u64::MAX - d, u64::MAX - d + 1, u64::MAX - 1, u64::MAX,
            ] {
                assert_eq!(check(x), x % d == 0, "mismatch for x={x}, d={d}");
            }
        }
    }

    #[test]
    fn unsigned_div_magic_is_exact_across_boundaries() {
        let divisors = [
            3u64,
            5,
            6,
            7,
            9,
            10,
            11,
            13,
            17,
            100,
            1000,
            65521,
            (1u64 << 31) - 1,
            (1u64 << 32) + 1,
            (1u64 << 63) + 1,
            u64::MAX - 1,
            u64::MAX,
        ];
        for d in divisors {
            let magic = unsigned_div_magic(d);
            let eval = |x: u64| match magic {
                UnsignedDivMagic::Simple { multiplier, shift } => {
                    (((u128::from(x) * u128::from(multiplier)) >> 64) as u64) >> shift
                }
                UnsignedDivMagic::Add { multiplier, shift } => {
                    let t = ((u128::from(x) * u128::from(multiplier)) >> 64) as u64;
                    (((x - t) >> 1) + t) >> shift
                }
            };
            let mut probes = vec![
                0,
                1,
                2,
                d.saturating_sub(2),
                d.saturating_sub(1),
                d,
                d.saturating_add(1),
                d.saturating_mul(2).saturating_sub(1),
                d.saturating_mul(2),
                u64::MAX / 2,
                u64::MAX - 2,
                u64::MAX - 1,
                u64::MAX,
            ];
            let mut s = 0x9e37_79b9_7f4a_7c15u64 ^ d;
            for _ in 0..256 {
                s = s.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                probes.push(s);
            }
            for x in probes {
                let q = eval(x);
                assert_eq!(q, x / d, "quotient mismatch for {x} / {d}");
                assert_eq!(x.wrapping_sub(q.wrapping_mul(d)), x % d, "rem mismatch for {x} % {d}");
            }
        }
    }

    #[test]
    fn scalar_variant_mask_falls_back_past_the_last_bit() {
        let mut variants: Vec<_> = (0..64).map(|i| (i.to_string(), Some(ValueShape::HeapText))).collect();
        variants[63].1 = None;
        assert_eq!(scalar_variant_mask(&variants), Some(1u64 << 63));
        variants.push(("64".into(), Some(ValueShape::U64)));
        assert_eq!(scalar_variant_mask(&variants), None);
    }
}
