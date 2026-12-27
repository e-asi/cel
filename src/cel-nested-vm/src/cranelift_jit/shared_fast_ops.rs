//! Shared fast-path Cranelift IR lowering across both Tier-1 Cranelift backends
//! (`lower.rs` native-stack/fiber JIT and `proc_stackless.rs` C1M stackless state-machine JIT).
//!
//! Pillar 10 (`#6`, `#23`, `#25`, `#30(JIT)`):
//! - Unifies `find_dead_ok_results`, `find_ephemeral_pack_u64`, and 64-bit `process_dict` hashing.
//! - Unifies inline `pdict_fast_ptr` / `OFF_CTX_PDICT_SLOTS_PTR` half-cache-line bucket probing
//!   (`PdictPut` & `PdictErase` discard, plus `PdictGet` k8/bytes fast paths) and all 23
//!   non-atomic `DirectTableOp` zero-`Value` `&[u8]` `(ptr, len)` C-ABI calls (`persistent_term`,
//!   `table`, `ordered_set_table`, `ets_*_u64`, `cache_table`, `bag_table`, `zset_table`).
//! - Unifies $O(1)$ `DispatchTable` + Cranelift `br_table` jump-table lowering for multi-clause
//!   integer / atom `case` decision trees.

use std::collections::HashMap;

use celc_mir::nested::{Exit, Function, Op, Reg};
use celc_mir::sum_layout::{SumVariant, ValueShape};
use cranelift_codegen::ir::condcodes::IntCC;
use cranelift_codegen::ir::{
    types, Block, BlockCall, InstBuilder, JumpTableData, MemFlags, StackSlot, Type,
    Value as ClifVal,
};
use cranelift_frontend::FunctionBuilder;

use super::branches::{DispatchTable, IntDispatchPlan};
use super::fuel_register::Counter;
use super::host_call::DirectTableOp;
use super::lower::{load_slot, slot_base, RuntimeHelperRefs};
use super::ops::{pack_slot_to_i64, unpack_slot_from_i64};
use super::{
    ShapeLayout, OFF_BINARY_HEADERS_PTR, OFF_CTX_PDICT_MASK, OFF_CTX_PDICT_SLOTS_PTR,
    OFF_PDICT_FAST_PTR, OFF_RET_SLOTS,
};

pub(super) fn find_dead_ok_results(func: &Function, live_regs: &[bool]) -> Vec<bool> {
    let mut dead_ok = vec![true; func.kinds.len()];
    for block in &func.blocks {
        for op in &block.operations {
            match op {
                Op::Test { .. } => {}
                Op::Extract {
                    dest,
                    source,
                    variant,
                } => {
                    if live_regs[dest.0]
                        && (matches!(variant, SumVariant::Ok)
                            || ShapeLayout::variant_info(&func.kinds[source.0], *variant)
                                .is_none_or(|(t, _)| t == 0))
                    {
                        dead_ok[source.0] = false;
                    }
                }
                _ => {
                    for r in celc_mir::nested::operand_iter(op) {
                        dead_ok[r.0] = false;
                    }
                }
            }
        }
        match &block.exit {
            Some(Exit::Return(r)) | Some(Exit::Branch { condition: r, .. }) => {
                dead_ok[r.0] = false;
            }
            Some(Exit::ReturnCaptured { reply, values }) => {
                for r in reply.iter().chain(values) {
                    dead_ok[r.0] = false;
                }
            }
            _ => {}
        }
    }
    dead_ok
}

#[inline]
pub(super) fn direct_table_binary_arg_indices(dop: DirectTableOp) -> &'static [usize] {
    match dop {
        DirectTableOp::PdictGet
        | DirectTableOp::PdictErase
        | DirectTableOp::PtermGet
        | DirectTableOp::PtermErase => &[0],
        DirectTableOp::PdictPut | DirectTableOp::PtermPut => &[0, 1],
        DirectTableOp::TableGet { .. }
        | DirectTableOp::TableRemove { .. }
        | DirectTableOp::OrderedNext
        | DirectTableOp::OrderedPrev
        | DirectTableOp::CacheGet
        | DirectTableOp::CacheKeyOp { .. }
        | DirectTableOp::ZSetScoreOp { .. }
        | DirectTableOp::ZSetMemberOp { .. } => &[1],
        DirectTableOp::TablePut { .. }
        | DirectTableOp::CachePut { .. }
        | DirectTableOp::BagKvOp { .. } => &[1, 2],
        DirectTableOp::OrderedFirst
        | DirectTableOp::OrderedLast
        | DirectTableOp::AtomicLoadU64
        | DirectTableOp::AtomicStoreU64
        | DirectTableOp::AtomicFetchAddU64
        | DirectTableOp::AtomicArrayLoadU64
        | DirectTableOp::AtomicArrayStoreU64
        | DirectTableOp::AtomicArrayFetchAddU64
        | DirectTableOp::EtsInsertU64_4
        | DirectTableOp::EtsLookupElementU64
        | DirectTableOp::EtsUpdateCounterU64
        | DirectTableOp::EtsUpdateElementU64
        | DirectTableOp::EtsMemberU64
        | DirectTableOp::EtsDeleteU64 => &[],
    }
}

/// Identify intra-block `BinaryPackU64` / `BinaryPackI64` calls whose output is consumed
/// exclusively as binary key/value arguments of `DirectTableOp` calls in the same basic block
/// (and never crosses a suspend boundary in `proc_stackless`).
pub(super) fn find_ephemeral_pack_u64_filtered(
    func: &Function,
    forbid_across_suspend: bool,
) -> HashMap<usize, (Reg, Reg)> {
    let mut cand: Vec<Option<(usize, usize, Reg, Reg)>> = vec![None; func.kinds.len()];
    for (bi, block) in func.blocks.iter().enumerate() {
        for (oi, op) in block.operations.iter().enumerate() {
            if let Op::Call { dest, name, args } = op {
                if args.len() == 2
                    && matches!(
                        super::codecs::operation(name),
                        Some(super::codecs::Codec::Value(
                            celc_parser::value_builtins::ValueBuiltin::BinaryPackU64
                                | celc_parser::value_builtins::ValueBuiltin::BinaryPackI64
                        ))
                    )
                {
                    cand[dest.0] = Some((bi, oi, args[0], args[1]));
                }
            }
        }
    }
    for (bi, block) in func.blocks.iter().enumerate() {
        for (oi, op) in block.operations.iter().enumerate() {
            match op {
                Op::Call { name, args, .. } | Op::CallUnit { name, args }
                    if super::host_call::direct_table_op(name).is_some() =>
                {
                    let dop = super::host_call::direct_table_op(name).unwrap();
                    let allowed_pos = direct_table_binary_arg_indices(dop);
                    for (idx, r) in args.iter().enumerate() {
                        if let Some((def_bi, _, _, _)) = cand[r.0] {
                            if def_bi != bi || !allowed_pos.contains(&idx) {
                                cand[r.0] = None;
                            }
                        }
                    }
                }
                _ => {
                    for r in celc_mir::nested::operand_iter(op) {
                        cand[r.0] = None;
                    }
                    if forbid_across_suspend {
                        if let Op::Call { name, .. } | Op::CallUnit { name, .. } = op {
                            let is_fast_non_suspending = super::print_builtin_kind(name)
                                .is_some()
                                || super::heap_cells::classify_heap_intrinsic(name).is_some()
                                || super::codecs::operation(name).is_some()
                                || super::host_call::direct_table_op(name).is_some();
                            if !is_fast_non_suspending {
                                // Invalidate any candidate defined before a potential suspend call in `bi`.
                                for entry in &mut cand {
                                    if let Some((def_bi, def_oi, _, _)) = *entry {
                                        if def_bi == bi && def_oi < oi {
                                            *entry = None;
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        match &block.exit {
            Some(Exit::Return(r)) | Some(Exit::Branch { condition: r, .. }) => {
                cand[r.0] = None;
            }
            Some(Exit::ReturnCaptured { reply, values }) => {
                for r in reply.iter().chain(values) {
                    cand[r.0] = None;
                }
            }
            _ => {}
        }
    }
    let mut out = HashMap::new();
    for (r_idx, item) in cand.into_iter().enumerate() {
        if let Some((_, _, w, l)) = item {
            out.insert(r_idx, (w, l));
        }
    }
    out
}

#[inline]
pub(super) fn emit_pdict_hash_u64_swapped(
    builder: &mut FunctionBuilder,
    k_ne: ClifVal,
    k_swapped: Option<ClifVal>,
) -> ClifVal {
    let r1 = builder.ins().rotl_imm(k_ne, 1);
    let kb = k_swapped.unwrap_or_else(|| builder.ins().bswap(k_ne));
    let folded = builder.ins().bxor(r1, kb);
    let x = builder
        .ins()
        .imul_imm(folded, crate::process_dict::PDICT_H1 as i64);
    let s32 = builder.ins().ushr_imm(x, 32);
    builder.ins().bxor(x, s32)
}

#[inline]
pub(super) fn try_emit_ephemeral_u64_pair_with<F>(
    builder: &mut FunctionBuilder,
    reg: Reg,
    mut get_reg0: F,
    const_ints: &[Option<u64>],
    ephemeral_pack_u64: &HashMap<usize, (Reg, Reg)>,
) -> Option<(ClifVal, ClifVal)>
where
    F: FnMut(&mut FunctionBuilder, Reg) -> ClifVal,
{
    let &(word_reg, little_reg) = ephemeral_pack_u64.get(&reg.0)?;
    let word = get_reg0(builder, word_reg);
    let pair = match const_ints[little_reg.0] {
        Some(0) => {
            let sw = builder.ins().bswap(word);
            if cfg!(target_endian = "little") {
                (sw, word)
            } else {
                (word, sw)
            }
        }
        Some(_) => {
            let sw = builder.ins().bswap(word);
            if cfg!(target_endian = "little") {
                (word, sw)
            } else {
                (sw, word)
            }
        }
        None => {
            let sw = builder.ins().bswap(word);
            let l = get_reg0(builder, little_reg);
            if cfg!(target_endian = "little") {
                (
                    builder.ins().select(l, word, sw),
                    builder.ins().select(l, sw, word),
                )
            } else {
                (
                    builder.ins().select(l, sw, word),
                    builder.ins().select(l, word, sw),
                )
            }
        }
    };
    Some(pair)
}

#[inline]
pub(super) fn emit_binary_slice_with<F>(
    builder: &mut FunctionBuilder,
    reg: Reg,
    slot: Option<StackSlot>,
    mut get_reg0: F,
    const_ints: &[Option<u64>],
    ephemeral_pack_u64: &HashMap<usize, (Reg, Reg)>,
    ctx_ptr: ClifVal,
    ptr_ty: Type,
) -> (ClifVal, ClifVal)
where
    F: FnMut(&mut FunctionBuilder, Reg) -> ClifVal,
{
    if let (Some((bytes_word, _)), Some(ss)) = (
        try_emit_ephemeral_u64_pair_with(
            builder,
            reg,
            &mut get_reg0,
            const_ints,
            ephemeral_pack_u64,
        ),
        slot,
    ) {
        builder.ins().stack_store(bytes_word, ss, 0);
        let ptr = builder.ins().stack_addr(ptr_ty, ss, 0);
        let len = builder.ins().iconst(ptr_ty, 8);
        return (ptr, len);
    }
    let h = get_reg0(builder, reg);
    let hdrs = builder
        .ins()
        .load(ptr_ty, MemFlags::trusted(), ctx_ptr, OFF_BINARY_HEADERS_PTR);
    let off = builder.ins().ishl_imm(h, 4);
    let addr = builder.ins().iadd(hdrs, off);
    let ptr = builder.ins().load(ptr_ty, MemFlags::trusted(), addr, 0);
    let len = builder.ins().load(ptr_ty, MemFlags::trusted(), addr, 8);
    (ptr, len)
}

/// Lower any non-atomic `DirectTableOp` (`Pdict*`, `Pterm*`, `Table*`, `Ordered*`, `Ets*`,
/// `Cache*`, `Bag*`, `ZSet*`) using shared inline `pdict` bucket-probing IR and zero-`Value`
/// `(ptr, len)` C-ABI helpers.
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
pub(super) fn lower_non_atomic_direct_table_op<F>(
    builder: &mut FunctionBuilder,
    func: &Function,
    dop: DirectTableOp,
    args: &[Reg],
    dest: Option<Reg>,
    mut get_reg0: F,
    const_ints: &[Option<u64>],
    ephemeral_pack_u64: &HashMap<usize, (Reg, Reg)>,
    dead_ok_results: &[bool],
    fused_get_len_sites: &std::collections::HashSet<usize>,
    ephemeral_bin_slot0: Option<StackSlot>,
    ephemeral_bin_slot1: Option<StackSlot>,
    helpers: &mut RuntimeHelperRefs<'_>,
    fuel: Counter,
    ctx_ptr: ClifVal,
    fault_block: Block,
) -> Result<Option<Vec<ClifVal>>, String>
where
    F: FnMut(&mut FunctionBuilder, Reg) -> ClifVal,
{
    let ptr_ty = builder.func.dfg.value_type(ctx_ptr);

    // 1. Inline half-cache-line bucket-probing fast path for PdictPut (discard, 8B -> 8B).
    if dop == DirectTableOp::PdictPut
        && dest.is_none_or(|d| matches!(func.kinds[d.0], ValueShape::Result(..)) && dead_ok_results[d.0])
        && ephemeral_pack_u64.contains_key(&args[0].0)
        && ephemeral_pack_u64.contains_key(&args[1].0)
    {
        let (k_ne, k_sw) = try_emit_ephemeral_u64_pair_with(
            builder,
            args[0],
            &mut get_reg0,
            const_ints,
            ephemeral_pack_u64,
        )
        .unwrap();
        let (v_ne, _) = try_emit_ephemeral_u64_pair_with(
            builder,
            args[1],
            &mut get_reg0,
            const_ints,
            ephemeral_pack_u64,
        )
        .unwrap();
        let mask = builder
            .ins()
            .load(types::I64, MemFlags::trusted(), ctx_ptr, OFF_CTX_PDICT_MASK);
        let has_mask = builder.ins().icmp_imm(IntCC::NotEqual, mask, 0);
        let norm_k = builder
            .ins()
            .icmp_imm(IntCC::UnsignedGreaterThanOrEqual, k_ne, 2);
        let can_fast = builder.ins().band(has_mask, norm_k);

        let hdr_ok_blk = builder.create_block();
        let init_probe_blk = builder.create_block();
        let ow_blk = builder.create_block();
        builder.append_block_param(ow_blk, ptr_ty);
        let check_01_ins_blk = builder.create_block();
        let try_emp0_blk = builder.create_block();
        let try_emp1_blk = builder.create_block();
        let loop_blk = builder.create_block();
        builder.append_block_param(loop_blk, types::I64);
        builder.append_block_param(loop_blk, types::I64);
        let other_k_blk = builder.create_block();
        let step_other_blk = builder.create_block();
        let check_ins_blk = builder.create_block();
        builder.append_block_param(check_ins_blk, ptr_ty);
        builder.append_block_param(check_ins_blk, types::I64);
        let ins_blk = builder.create_block();
        builder.append_block_param(ins_blk, ptr_ty);
        let slow_blk = builder.create_block();
        builder.set_cold_block(slow_blk);
        let slow_fault_blk = builder.create_block();
        builder.set_cold_block(slow_fault_blk);
        builder.append_block_param(slow_fault_blk, types::I8);
        let slow_ok_blk = builder.create_block();
        let done_blk = builder.create_block();
        builder.append_block_param(done_blk, types::I64);
        builder.append_block_param(done_blk, types::I64);

        builder.ins().brif(can_fast, hdr_ok_blk, &[], slow_blk, &[]);

        builder.switch_to_block(hdr_ok_blk);
        let hdr = builder
            .ins()
            .load(ptr_ty, MemFlags::trusted(), ctx_ptr, OFF_PDICT_FAST_PTR);
        let slots = builder
            .ins()
            .load(ptr_ty, MemFlags::trusted(), ctx_ptr, OFF_CTX_PDICT_SLOTS_PTR);
        let gen_len = builder.ins().load(
            types::I64,
            MemFlags::trusted(),
            hdr,
            crate::process_dict::OFF_PDICT_GEN_LEN,
        );
        let no_gen = builder.ins().icmp_imm(IntCC::Equal, gen_len, 0);
        builder
            .ins()
            .brif(no_gen, init_probe_blk, &[], slow_blk, &[]);

        builder.switch_to_block(init_probe_blk);
        let hash = emit_pdict_hash_u64_swapped(builder, k_ne, Some(k_sw));
        let idx0 = builder.ins().band(hash, mask);
        let idx0_ptr = if ptr_ty == types::I64 {
            idx0
        } else {
            builder.ins().ireduce(ptr_ty, idx0)
        };
        let off0 = builder.ins().ishl_imm(idx0_ptr, 4);
        let slot0 = builder.ins().iadd(slots, off0);
        let ek0 = builder
            .ins()
            .load(types::I64, MemFlags::trusted(), slot0, 0);

        let idx1 = builder.ins().bxor_imm(idx0, 1);
        let idx1_ptr = if ptr_ty == types::I64 {
            idx1
        } else {
            builder.ins().ireduce(ptr_ty, idx1)
        };
        let off1 = builder.ins().ishl_imm(idx1_ptr, 4);
        let slot1 = builder.ins().iadd(slots, off1);
        let ek1 = builder
            .ins()
            .load(types::I64, MemFlags::trusted(), slot1, 0);

        let eq0 = builder.ins().icmp(IntCC::Equal, ek0, k_ne);
        let eq1 = builder.ins().icmp(IntCC::Equal, ek1, k_ne);
        let hit01 = builder.ins().bor(eq0, eq1);
        let ow_slot = builder.ins().select(eq0, slot0, slot1);
        builder
            .ins()
            .brif(hit01, ow_blk, &[ow_slot], check_01_ins_blk, &[]);

        builder.switch_to_block(ow_blk);
        let target_ow = builder.block_params(ow_blk)[0];
        builder.ins().store(MemFlags::trusted(), v_ne, target_ow, 8);
        let z0 = builder.ins().iconst(types::I64, 0);
        let neg1_0 = builder.ins().iconst(types::I64, -1);
        builder.ins().jump(done_blk, &[z0, neg1_0]);

        builder.switch_to_block(check_01_ins_blk);
        let emp0 = builder.ins().icmp_imm(IntCC::Equal, ek0, 0);
        builder
            .ins()
            .brif(emp0, try_emp0_blk, &[], try_emp1_blk, &[]);

        builder.switch_to_block(try_emp0_blk);
        let z_saw0 = builder.ins().iconst(types::I64, 0);
        builder.ins().jump(check_ins_blk, &[slot0, z_saw0]);

        builder.switch_to_block(try_emp1_blk);
        let tomb0 = builder.ins().icmp_imm(IntCC::Equal, ek0, 1);
        let z_c = builder.ins().iconst(types::I64, 0);
        let o_c = builder.ins().iconst(types::I64, 1);
        let saw0 = builder.ins().select(tomb0, o_c, z_c);
        let emp1 = builder.ins().icmp_imm(IntCC::Equal, ek1, 0);
        let tomb1 = builder.ins().icmp_imm(IntCC::Equal, ek1, 1);
        let saw01 = builder.ins().select(tomb1, o_c, saw0);
        let idx0_or1 = builder.ins().bor_imm(idx0, 1);
        let idx2_raw = builder.ins().iadd_imm(idx0_or1, 1);
        let idx2 = builder.ins().band(idx2_raw, mask);
        builder.ins().brif(
            emp1,
            check_ins_blk,
            &[slot1, saw0],
            loop_blk,
            &[idx2, saw01],
        );

        builder.switch_to_block(loop_blk);
        let idx64 = builder.block_params(loop_blk)[0];
        let saw_tomb = builder.block_params(loop_blk)[1];
        let idx_ptr = if ptr_ty == types::I64 {
            idx64
        } else {
            builder.ins().ireduce(ptr_ty, idx64)
        };
        let slot_off = builder.ins().ishl_imm(idx_ptr, 4);
        let slot_addr = builder.ins().iadd(slots, slot_off);
        let ek = builder
            .ins()
            .load(types::I64, MemFlags::trusted(), slot_addr, 0);
        let k_eq = builder.ins().icmp(IntCC::Equal, ek, k_ne);
        builder
            .ins()
            .brif(k_eq, ow_blk, &[slot_addr], other_k_blk, &[]);

        builder.switch_to_block(other_k_blk);
        let is_emp = builder.ins().icmp_imm(IntCC::Equal, ek, 0);
        builder.ins().brif(
            is_emp,
            check_ins_blk,
            &[slot_addr, saw_tomb],
            step_other_blk,
            &[],
        );

        builder.switch_to_block(step_other_blk);
        let is_tomb = builder.ins().icmp_imm(IntCC::Equal, ek, 1);
        let one_t = builder.ins().iconst(types::I64, 1);
        let next_saw = builder.ins().select(is_tomb, one_t, saw_tomb);
        let n2 = builder.ins().iadd_imm(idx64, 1);
        let n2_masked = builder.ins().band(n2, mask);
        builder.ins().jump(loop_blk, &[n2_masked, next_saw]);

        builder.switch_to_block(check_ins_blk);
        let cand_slot = builder.block_params(check_ins_blk)[0];
        let cand_saw = builder.block_params(check_ins_blk)[1];
        let no_tomb = builder.ins().icmp_imm(IntCC::Equal, cand_saw, 0);
        let used = builder.ins().load(
            types::I64,
            MemFlags::trusted(),
            hdr,
            crate::process_dict::OFF_PDICT_USED,
        );
        let used2 = builder.ins().ishl_imm(used, 1);
        let under_half = builder.ins().icmp(IntCC::UnsignedLessThan, used2, mask);
        let can_ins = builder.ins().band(no_tomb, under_half);
        builder
            .ins()
            .brif(can_ins, ins_blk, &[cand_slot], slow_blk, &[]);

        builder.switch_to_block(ins_blk);
        let ins_slot = builder.block_params(ins_blk)[0];
        builder.ins().store(MemFlags::trusted(), k_ne, ins_slot, 0);
        builder.ins().store(MemFlags::trusted(), v_ne, ins_slot, 8);
        let cur_len = builder.ins().load(
            types::I64,
            MemFlags::trusted(),
            hdr,
            crate::process_dict::OFF_PDICT_LEN,
        );
        let next_len = builder.ins().iadd_imm(cur_len, 1);
        builder.ins().store(
            MemFlags::trusted(),
            next_len,
            hdr,
            crate::process_dict::OFF_PDICT_LEN,
        );
        let next_used = builder.ins().iadd_imm(used, 1);
        builder.ins().store(
            MemFlags::trusted(),
            next_used,
            hdr,
            crate::process_dict::OFF_PDICT_USED,
        );
        let cur_bytes = builder.ins().load(
            ptr_ty,
            MemFlags::trusted(),
            hdr,
            crate::process_dict::OFF_PDICT_BYTES,
        );
        let next_bytes = builder.ins().iadd_imm(cur_bytes, 16);
        builder.ins().store(
            MemFlags::trusted(),
            next_bytes,
            hdr,
            crate::process_dict::OFF_PDICT_BYTES,
        );
        let z1 = builder.ins().iconst(types::I64, 0);
        let neg1_1 = builder.ins().iconst(types::I64, -1);
        builder.ins().jump(done_blk, &[z1, neg1_1]);

        builder.switch_to_block(slow_blk);
        let call = helpers.call_pdict_put_k8_v8_discard(builder, &[ctx_ptr, k_ne, v_ne]);
        let status = builder.inst_results(call)[0];
        builder
            .ins()
            .brif(status, slow_fault_blk, &[status], slow_ok_blk, &[]);

        builder.switch_to_block(slow_fault_blk);
        let f_st = builder.block_params(slow_fault_blk)[0];
        let cf_err = fuel.get(builder);
        let nf_err = builder.ins().iadd_imm(cf_err, -2);
        fuel.set(builder, nf_err);
        builder.ins().jump(fault_block, &[f_st]);

        builder.switch_to_block(slow_ok_blk);
        let s0 = load_slot(builder, ctx_ptr, OFF_RET_SLOTS, 0);
        let s1 = load_slot(builder, ctx_ptr, OFF_RET_SLOTS, 8);
        builder.ins().jump(done_blk, &[s0, s1]);

        builder.switch_to_block(done_blk);
        let cur_f = fuel.get(builder);
        let next_f = builder.ins().iadd_imm(cur_f, -2);
        fuel.set(builder, next_f);
        if let Some(dest_r) = dest {
            let d_params = builder.block_params(done_blk).to_vec();
            let layout = ShapeLayout::of(&func.kinds[dest_r.0]).ok_or("unsupported host result")?;
            let vals = layout
                .slots
                .into_iter()
                .enumerate()
                .map(|(i, ty)| {
                    if i >= 2 {
                        builder.ins().iconst(ty, 0)
                    } else {
                        unpack_slot_from_i64(builder, d_params[i], ty)
                    }
                })
                .collect();
            return Ok(Some(vals));
        }
        return Ok(None);
    }

    // 2. Inline half-cache-line bucket-probing fast path for PdictErase (discard, 8B).
    if dop == DirectTableOp::PdictErase
        && dest.is_none_or(|d| matches!(func.kinds[d.0], ValueShape::Result(..)) && dead_ok_results[d.0])
        && ephemeral_pack_u64.contains_key(&args[0].0)
    {
        let (k_ne, k_sw) = try_emit_ephemeral_u64_pair_with(
            builder,
            args[0],
            &mut get_reg0,
            const_ints,
            ephemeral_pack_u64,
        )
        .unwrap();
        let mask = builder
            .ins()
            .load(types::I64, MemFlags::trusted(), ctx_ptr, OFF_CTX_PDICT_MASK);
        let has_mask = builder.ins().icmp_imm(IntCC::NotEqual, mask, 0);
        let norm_k = builder
            .ins()
            .icmp_imm(IntCC::UnsignedGreaterThanOrEqual, k_ne, 2);
        let can_fast = builder.ins().band(has_mask, norm_k);

        let hdr_ok_blk = builder.create_block();
        let init_probe_blk = builder.create_block();
        let after_01_blk = builder.create_block();
        let loop_blk = builder.create_block();
        builder.append_block_param(loop_blk, types::I64);
        let other_k_blk = builder.create_block();
        let step_blk = builder.create_block();
        let miss_blk = builder.create_block();
        let noop_blk = builder.create_block();
        let del_blk = builder.create_block();
        builder.append_block_param(del_blk, types::I64);
        builder.append_block_param(del_blk, ptr_ty);
        let slow_blk = builder.create_block();
        builder.set_cold_block(slow_blk);
        let slow_fault_blk = builder.create_block();
        builder.set_cold_block(slow_fault_blk);
        builder.append_block_param(slow_fault_blk, types::I8);
        let slow_ok_blk = builder.create_block();
        let done_blk = builder.create_block();
        builder.append_block_param(done_blk, types::I64);
        builder.append_block_param(done_blk, types::I64);

        builder.ins().brif(can_fast, hdr_ok_blk, &[], slow_blk, &[]);

        builder.switch_to_block(hdr_ok_blk);
        let hdr = builder
            .ins()
            .load(ptr_ty, MemFlags::trusted(), ctx_ptr, OFF_PDICT_FAST_PTR);
        let slots = builder
            .ins()
            .load(ptr_ty, MemFlags::trusted(), ctx_ptr, OFF_CTX_PDICT_SLOTS_PTR);
        let cur_len = builder.ins().load(
            types::I64,
            MemFlags::trusted(),
            hdr,
            crate::process_dict::OFF_PDICT_LEN,
        );
        let small_tbl = builder.ins().icmp_imm(IntCC::UnsignedLessThan, mask, 4095);
        let four64 = builder.ins().iconst(types::I64, 4);
        let mask_div64 = builder.ins().ushr_imm(mask, 6);
        let min_big = builder.ins().iadd_imm(mask_div64, 5);
        let min_len = builder.ins().select(small_tbl, four64, min_big);
        let no_shrink = builder
            .ins()
            .icmp(IntCC::UnsignedGreaterThanOrEqual, cur_len, min_len);
        builder
            .ins()
            .brif(no_shrink, init_probe_blk, &[], slow_blk, &[]);

        builder.switch_to_block(init_probe_blk);
        let hash = emit_pdict_hash_u64_swapped(builder, k_ne, Some(k_sw));
        let idx0 = builder.ins().band(hash, mask);
        let idx0_ptr = if ptr_ty == types::I64 {
            idx0
        } else {
            builder.ins().ireduce(ptr_ty, idx0)
        };
        let off0 = builder.ins().ishl_imm(idx0_ptr, 4);
        let slot0 = builder.ins().iadd(slots, off0);
        let ek0 = builder
            .ins()
            .load(types::I64, MemFlags::trusted(), slot0, 0);

        let idx1 = builder.ins().bxor_imm(idx0, 1);
        let idx1_ptr = if ptr_ty == types::I64 {
            idx1
        } else {
            builder.ins().ireduce(ptr_ty, idx1)
        };
        let off1 = builder.ins().ishl_imm(idx1_ptr, 4);
        let slot1 = builder.ins().iadd(slots, off1);
        let ek1 = builder
            .ins()
            .load(types::I64, MemFlags::trusted(), slot1, 0);

        let eq0 = builder.ins().icmp(IntCC::Equal, ek0, k_ne);
        let eq1 = builder.ins().icmp(IntCC::Equal, ek1, k_ne);
        let hit01 = builder.ins().bor(eq0, eq1);
        let hit_idx = builder.ins().select(eq0, idx0, idx1);
        let hit_slot = builder.ins().select(eq0, slot0, slot1);
        builder
            .ins()
            .brif(hit01, del_blk, &[hit_idx, hit_slot], after_01_blk, &[]);

        builder.switch_to_block(after_01_blk);
        let z0 = builder.ins().icmp_imm(IntCC::Equal, ek0, 0);
        let z1 = builder.ins().icmp_imm(IntCC::Equal, ek1, 0);
        let any_z = builder.ins().bor(z0, z1);
        let idx0_or1 = builder.ins().bor_imm(idx0, 1);
        let idx2_raw = builder.ins().iadd_imm(idx0_or1, 1);
        let idx2 = builder.ins().band(idx2_raw, mask);
        builder
            .ins()
            .brif(any_z, miss_blk, &[], loop_blk, &[idx2]);

        builder.switch_to_block(loop_blk);
        let idx64 = builder.block_params(loop_blk)[0];
        let idx_ptr = if ptr_ty == types::I64 {
            idx64
        } else {
            builder.ins().ireduce(ptr_ty, idx64)
        };
        let slot_off = builder.ins().ishl_imm(idx_ptr, 4);
        let slot_addr = builder.ins().iadd(slots, slot_off);
        let ek = builder
            .ins()
            .load(types::I64, MemFlags::trusted(), slot_addr, 0);
        let k_eq = builder.ins().icmp(IntCC::Equal, ek, k_ne);
        builder
            .ins()
            .brif(k_eq, del_blk, &[idx64, slot_addr], other_k_blk, &[]);

        builder.switch_to_block(other_k_blk);
        let is_zero = builder.ins().icmp_imm(IntCC::Equal, ek, 0);
        builder
            .ins()
            .brif(is_zero, miss_blk, &[], step_blk, &[]);

        builder.switch_to_block(step_blk);
        let n_raw = builder.ins().iadd_imm(idx64, 1);
        let n_idx = builder.ins().band(n_raw, mask);
        builder.ins().jump(loop_blk, &[n_idx]);

        builder.switch_to_block(miss_blk);
        let gen_len = builder.ins().load(
            types::I64,
            MemFlags::trusted(),
            hdr,
            crate::process_dict::OFF_PDICT_GEN_LEN,
        );
        let has_gen = builder.ins().icmp_imm(IntCC::NotEqual, gen_len, 0);
        builder
            .ins()
            .brif(has_gen, slow_blk, &[], noop_blk, &[]);

        builder.switch_to_block(noop_blk);
        let z_n = builder.ins().iconst(types::I64, 0);
        let neg1_n = builder.ins().iconst(types::I64, -1);
        builder.ins().jump(done_blk, &[z_n, neg1_n]);

        builder.switch_to_block(del_blk);
        let d_idx64 = builder.block_params(del_blk)[0];
        let d_slot_addr = builder.block_params(del_blk)[1];
        let p_idx64 = builder.ins().bxor_imm(d_idx64, 1);
        let p_idx_ptr = if ptr_ty == types::I64 {
            p_idx64
        } else {
            builder.ins().ireduce(ptr_ty, p_idx64)
        };
        let p_slot_off = builder.ins().ishl_imm(p_idx_ptr, 4);
        let p_slot_addr = builder.ins().iadd(slots, p_slot_off);
        let p_ek = builder
            .ins()
            .load(types::I64, MemFlags::trusted(), p_slot_addr, 0);
        let p_emp = builder.ins().icmp_imm(IntCC::Equal, p_ek, 0);

        let d_or1 = builder.ins().bor_imm(d_idx64, 1);
        let np_raw = builder.ins().iadd_imm(d_or1, 1);
        let np_idx64 = builder.ins().band(np_raw, mask);
        let np_idx_ptr = if ptr_ty == types::I64 {
            np_idx64
        } else {
            builder.ins().ireduce(ptr_ty, np_idx64)
        };
        let np_slot_off = builder.ins().ishl_imm(np_idx_ptr, 4);
        let np_slot_addr = builder.ins().iadd(slots, np_slot_off);
        let np_ek = builder
            .ins()
            .load(types::I64, MemFlags::trusted(), np_slot_addr, 0);
        let np_emp = builder.ins().icmp_imm(IntCC::Equal, np_ek, 0);

        let can_zero = builder.ins().band(p_emp, np_emp);
        let z_st = builder.ins().iconst(types::I64, 0);
        let o_st = builder.ins().iconst(types::I64, 1);
        let new_ek = builder.ins().select(can_zero, z_st, o_st);
        builder
            .ins()
            .store(MemFlags::trusted(), new_ek, d_slot_addr, 0);
        let used = builder.ins().load(
            types::I64,
            MemFlags::trusted(),
            hdr,
            crate::process_dict::OFF_PDICT_USED,
        );
        let used_dec = builder.ins().select(can_zero, o_st, z_st);
        let next_used = builder.ins().isub(used, used_dec);
        builder.ins().store(
            MemFlags::trusted(),
            next_used,
            hdr,
            crate::process_dict::OFF_PDICT_USED,
        );
        let next_len = builder.ins().iadd_imm(cur_len, -1);
        builder.ins().store(
            MemFlags::trusted(),
            next_len,
            hdr,
            crate::process_dict::OFF_PDICT_LEN,
        );
        let cur_bytes = builder.ins().load(
            ptr_ty,
            MemFlags::trusted(),
            hdr,
            crate::process_dict::OFF_PDICT_BYTES,
        );
        let next_bytes = builder.ins().iadd_imm(cur_bytes, -16);
        builder.ins().store(
            MemFlags::trusted(),
            next_bytes,
            hdr,
            crate::process_dict::OFF_PDICT_BYTES,
        );
        let neg1_d = builder.ins().iconst(types::I64, -1);
        builder.ins().jump(done_blk, &[z_st, neg1_d]);

        builder.switch_to_block(slow_blk);
        let call = helpers.call_pdict_erase_k8_discard(builder, &[ctx_ptr, k_ne]);
        let status = builder.inst_results(call)[0];
        builder
            .ins()
            .brif(status, slow_fault_blk, &[status], slow_ok_blk, &[]);

        builder.switch_to_block(slow_fault_blk);
        let f_st = builder.block_params(slow_fault_blk)[0];
        let cf_err = fuel.get(builder);
        let nf_err = builder.ins().iadd_imm(cf_err, -2);
        fuel.set(builder, nf_err);
        builder.ins().jump(fault_block, &[f_st]);

        builder.switch_to_block(slow_ok_blk);
        let s0 = load_slot(builder, ctx_ptr, OFF_RET_SLOTS, 0);
        let s1 = load_slot(builder, ctx_ptr, OFF_RET_SLOTS, 8);
        builder.ins().jump(done_blk, &[s0, s1]);

        builder.switch_to_block(done_blk);
        let cur_f = fuel.get(builder);
        let next_f = builder.ins().iadd_imm(cur_f, -2);
        fuel.set(builder, next_f);
        if let Some(dest_r) = dest {
            let d_params = builder.block_params(done_blk).to_vec();
            let layout = ShapeLayout::of(&func.kinds[dest_r.0]).ok_or("unsupported host result")?;
            let vals = layout
                .slots
                .into_iter()
                .enumerate()
                .map(|(i, ty)| {
                    if i >= 2 {
                        builder.ins().iconst(ty, 0)
                    } else {
                        unpack_slot_from_i64(builder, d_params[i], ty)
                    }
                })
                .collect();
            return Ok(Some(vals));
        }
        return Ok(None);
    }

    // 3. Zero-`Value` `(ptr, len)` C-ABI lowering for all non-atomic DirectTableOps.
    let (call, fuel_cost) = match dop {
        DirectTableOp::PdictGet => {
            let (kp, kl) = emit_binary_slice_with(
                builder,
                args[0],
                ephemeral_bin_slot0,
                &mut get_reg0,
                const_ints,
                ephemeral_pack_u64,
                ctx_ptr,
                ptr_ty,
            );
            (helpers.call_pdict_get_bytes(builder, &[ctx_ptr, kp, kl]), 2i64)
        }
        DirectTableOp::PdictPut => {
            let discard = dest.is_none_or(|d| {
                matches!(func.kinds[d.0], ValueShape::Result(..)) && dead_ok_results[d.0]
            });
            let (kp, kl) = emit_binary_slice_with(
                builder,
                args[0],
                ephemeral_bin_slot0,
                &mut get_reg0,
                const_ints,
                ephemeral_pack_u64,
                ctx_ptr,
                ptr_ty,
            );
            let (vp, vl) = emit_binary_slice_with(
                builder,
                args[1],
                ephemeral_bin_slot1,
                &mut get_reg0,
                const_ints,
                ephemeral_pack_u64,
                ctx_ptr,
                ptr_ty,
            );
            let dflag = builder.ins().iconst(types::I8, i64::from(discard));
            (
                helpers.call_pdict_put_bytes(builder, &[ctx_ptr, kp, kl, vp, vl, dflag]),
                2i64,
            )
        }
        DirectTableOp::PdictErase => {
            let discard = dest.is_none_or(|d| {
                matches!(func.kinds[d.0], ValueShape::Result(..)) && dead_ok_results[d.0]
            });
            let (kp, kl) = emit_binary_slice_with(
                builder,
                args[0],
                ephemeral_bin_slot0,
                &mut get_reg0,
                const_ints,
                ephemeral_pack_u64,
                ctx_ptr,
                ptr_ty,
            );
            let dflag = builder.ins().iconst(types::I8, i64::from(discard));
            (
                helpers.call_pdict_erase_bytes(builder, &[ctx_ptr, kp, kl, dflag]),
                2i64,
            )
        }
        DirectTableOp::PtermGet => {
            let (kp, kl) = emit_binary_slice_with(
                builder,
                args[0],
                ephemeral_bin_slot0,
                &mut get_reg0,
                const_ints,
                ephemeral_pack_u64,
                ctx_ptr,
                ptr_ty,
            );
            if dest.is_some_and(|d| fused_get_len_sites.contains(&d.0)) {
                (helpers.call_pterm_get_len_bytes(builder, &[ctx_ptr, kp, kl]), 2i64)
            } else {
                (helpers.call_pterm_get_bytes(builder, &[ctx_ptr, kp, kl]), 2i64)
            }
        }
        DirectTableOp::PtermPut => {
            let (kp, kl) = emit_binary_slice_with(
                builder,
                args[0],
                ephemeral_bin_slot0,
                &mut get_reg0,
                const_ints,
                ephemeral_pack_u64,
                ctx_ptr,
                ptr_ty,
            );
            let (vp, vl) = emit_binary_slice_with(
                builder,
                args[1],
                ephemeral_bin_slot1,
                &mut get_reg0,
                const_ints,
                ephemeral_pack_u64,
                ctx_ptr,
                ptr_ty,
            );
            (
                helpers.call_pterm_put_bytes(builder, &[ctx_ptr, kp, kl, vp, vl]),
                2i64,
            )
        }
        DirectTableOp::PtermErase => {
            let (kp, kl) = emit_binary_slice_with(
                builder,
                args[0],
                ephemeral_bin_slot0,
                &mut get_reg0,
                const_ints,
                ephemeral_pack_u64,
                ctx_ptr,
                ptr_ty,
            );
            (
                helpers.call_pterm_erase_bytes(builder, &[ctx_ptr, kp, kl]),
                2i64,
            )
        }
        DirectTableOp::TableGet { ordered } => {
            let id = get_reg0(builder, args[0]);
            let (kp, kl) = emit_binary_slice_with(
                builder,
                args[1],
                ephemeral_bin_slot0,
                &mut get_reg0,
                const_ints,
                ephemeral_pack_u64,
                ctx_ptr,
                ptr_ty,
            );
            let oflag = builder.ins().iconst(types::I8, i64::from(ordered));
            if dest.is_some_and(|d| fused_get_len_sites.contains(&d.0)) {
                (
                    helpers.call_table_get_len_bytes(builder, &[ctx_ptr, id, kp, kl, oflag]),
                    2i64,
                )
            } else {
                (
                    helpers.call_table_get_bytes(builder, &[ctx_ptr, id, kp, kl, oflag]),
                    2i64,
                )
            }
        }
        DirectTableOp::TablePut { ordered, if_absent } => {
            let id = get_reg0(builder, args[0]);
            let (kp, kl) = emit_binary_slice_with(
                builder,
                args[1],
                ephemeral_bin_slot0,
                &mut get_reg0,
                const_ints,
                ephemeral_pack_u64,
                ctx_ptr,
                ptr_ty,
            );
            let (vp, vl) = emit_binary_slice_with(
                builder,
                args[2],
                ephemeral_bin_slot1,
                &mut get_reg0,
                const_ints,
                ephemeral_pack_u64,
                ctx_ptr,
                ptr_ty,
            );
            let flags = u8::from(ordered) | (u8::from(if_absent) << 1);
            let fval = builder.ins().iconst(types::I8, i64::from(flags));
            (
                helpers.call_table_put_bytes(builder, &[ctx_ptr, id, kp, kl, vp, vl, fval]),
                2i64,
            )
        }
        DirectTableOp::TableRemove { ordered } => {
            let id = get_reg0(builder, args[0]);
            let (kp, kl) = emit_binary_slice_with(
                builder,
                args[1],
                ephemeral_bin_slot0,
                &mut get_reg0,
                const_ints,
                ephemeral_pack_u64,
                ctx_ptr,
                ptr_ty,
            );
            let oflag = builder.ins().iconst(types::I8, i64::from(ordered));
            (
                helpers.call_table_remove_bytes(builder, &[ctx_ptr, id, kp, kl, oflag]),
                2i64,
            )
        }
        DirectTableOp::OrderedFirst => {
            let id = get_reg0(builder, args[0]);
            let rev = builder.ins().iconst(types::I8, 0);
            (
                helpers.call_ordered_first_bytes(builder, &[ctx_ptr, id, rev]),
                2i64,
            )
        }
        DirectTableOp::OrderedLast => {
            let id = get_reg0(builder, args[0]);
            let rev = builder.ins().iconst(types::I8, 1);
            (
                helpers.call_ordered_first_bytes(builder, &[ctx_ptr, id, rev]),
                2i64,
            )
        }
        DirectTableOp::OrderedNext => {
            let id = get_reg0(builder, args[0]);
            let (kp, kl) = emit_binary_slice_with(
                builder,
                args[1],
                ephemeral_bin_slot0,
                &mut get_reg0,
                const_ints,
                ephemeral_pack_u64,
                ctx_ptr,
                ptr_ty,
            );
            let rev = builder.ins().iconst(types::I8, 0);
            (
                helpers.call_ordered_next_bytes(builder, &[ctx_ptr, id, kp, kl, rev]),
                2i64,
            )
        }
        DirectTableOp::OrderedPrev => {
            let id = get_reg0(builder, args[0]);
            let (kp, kl) = emit_binary_slice_with(
                builder,
                args[1],
                ephemeral_bin_slot0,
                &mut get_reg0,
                const_ints,
                ephemeral_pack_u64,
                ctx_ptr,
                ptr_ty,
            );
            let rev = builder.ins().iconst(types::I8, 1);
            (
                helpers.call_ordered_next_bytes(builder, &[ctx_ptr, id, kp, kl, rev]),
                2i64,
            )
        }
        DirectTableOp::EtsInsertU64_4 => {
            let id = get_reg0(builder, args[0]);
            let c0 = get_reg0(builder, args[1]);
            let c1 = get_reg0(builder, args[2]);
            let c2 = get_reg0(builder, args[3]);
            let c3 = get_reg0(builder, args[4]);
            (
                helpers.call_ets_insert_u64_4(builder, &[ctx_ptr, id, c0, c1, c2, c3]),
                1i64,
            )
        }
        DirectTableOp::EtsLookupElementU64 => {
            let id = get_reg0(builder, args[0]);
            let key = get_reg0(builder, args[1]);
            let col = get_reg0(builder, args[2]);
            (
                helpers.call_ets_lookup_element_u64(builder, &[ctx_ptr, id, key, col]),
                1i64,
            )
        }
        DirectTableOp::EtsUpdateCounterU64 => {
            let id = get_reg0(builder, args[0]);
            let key = get_reg0(builder, args[1]);
            let col = get_reg0(builder, args[2]);
            let delta = get_reg0(builder, args[3]);
            (
                helpers.call_ets_update_counter_u64(builder, &[ctx_ptr, id, key, col, delta]),
                1i64,
            )
        }
        DirectTableOp::EtsUpdateElementU64 => {
            let id = get_reg0(builder, args[0]);
            let key = get_reg0(builder, args[1]);
            let col = get_reg0(builder, args[2]);
            let val = get_reg0(builder, args[3]);
            (
                helpers.call_ets_update_element_u64(builder, &[ctx_ptr, id, key, col, val]),
                1i64,
            )
        }
        DirectTableOp::EtsMemberU64 => {
            let id = get_reg0(builder, args[0]);
            let key = get_reg0(builder, args[1]);
            (helpers.call_ets_member_u64(builder, &[ctx_ptr, id, key]), 1i64)
        }
        DirectTableOp::EtsDeleteU64 => {
            let id = get_reg0(builder, args[0]);
            let key = get_reg0(builder, args[1]);
            (helpers.call_ets_delete_u64(builder, &[ctx_ptr, id, key]), 1i64)
        }
        DirectTableOp::CacheGet => {
            let id = get_reg0(builder, args[0]);
            let (kp, kl) = emit_binary_slice_with(
                builder,
                args[1],
                ephemeral_bin_slot0,
                &mut get_reg0,
                const_ints,
                ephemeral_pack_u64,
                ctx_ptr,
                ptr_ty,
            );
            (
                helpers.call_cache_get_bytes(builder, &[ctx_ptr, id, kp, kl]),
                2i64,
            )
        }
        DirectTableOp::CachePut { with_ttl } => {
            let id = get_reg0(builder, args[0]);
            let (kp, kl) = emit_binary_slice_with(
                builder,
                args[1],
                ephemeral_bin_slot0,
                &mut get_reg0,
                const_ints,
                ephemeral_pack_u64,
                ctx_ptr,
                ptr_ty,
            );
            let (vp, vl) = emit_binary_slice_with(
                builder,
                args[2],
                ephemeral_bin_slot1,
                &mut get_reg0,
                const_ints,
                ephemeral_pack_u64,
                ctx_ptr,
                ptr_ty,
            );
            let ttl = if with_ttl {
                get_reg0(builder, args[3])
            } else {
                builder.ins().iconst(types::I64, 0)
            };
            let wflag = builder.ins().iconst(types::I8, i64::from(with_ttl));
            (
                helpers.call_cache_put_bytes(builder, &[ctx_ptr, id, kp, kl, vp, vl, ttl, wflag]),
                2i64,
            )
        }
        DirectTableOp::CacheKeyOp { op } => {
            let id = get_reg0(builder, args[0]);
            let (kp, kl) = emit_binary_slice_with(
                builder,
                args[1],
                ephemeral_bin_slot0,
                &mut get_reg0,
                const_ints,
                ephemeral_pack_u64,
                ctx_ptr,
                ptr_ty,
            );
            let opv = builder.ins().iconst(types::I8, i64::from(op));
            (
                helpers.call_cache_key_op_bytes(builder, &[ctx_ptr, id, kp, kl, opv]),
                2i64,
            )
        }
        DirectTableOp::BagKvOp { duplicate, op } => {
            let id = get_reg0(builder, args[0]);
            let (kp, kl) = emit_binary_slice_with(
                builder,
                args[1],
                ephemeral_bin_slot0,
                &mut get_reg0,
                const_ints,
                ephemeral_pack_u64,
                ctx_ptr,
                ptr_ty,
            );
            let (vp, vl) = emit_binary_slice_with(
                builder,
                args[2],
                ephemeral_bin_slot1,
                &mut get_reg0,
                const_ints,
                ephemeral_pack_u64,
                ctx_ptr,
                ptr_ty,
            );
            let flags = u8::from(duplicate) | (op << 1);
            let fval = builder.ins().iconst(types::I8, i64::from(flags));
            (
                helpers.call_bag_kv_bytes(builder, &[ctx_ptr, id, kp, kl, vp, vl, fval]),
                2i64,
            )
        }
        DirectTableOp::ZSetScoreOp { incr } => {
            let id = get_reg0(builder, args[0]);
            let (mp, ml) = emit_binary_slice_with(
                builder,
                args[1],
                ephemeral_bin_slot0,
                &mut get_reg0,
                const_ints,
                ephemeral_pack_u64,
                ctx_ptr,
                ptr_ty,
            );
            let raw_score = get_reg0(builder, args[2]);
            let score_ty = builder.func.dfg.value_type(raw_score);
            let score_bits = pack_slot_to_i64(builder, raw_score, score_ty);
            let iflag = builder.ins().iconst(types::I8, i64::from(incr));
            (
                helpers.call_zset_score_bytes(builder, &[ctx_ptr, id, mp, ml, score_bits, iflag]),
                2i64,
            )
        }
        DirectTableOp::ZSetMemberOp { op } => {
            let id = get_reg0(builder, args[0]);
            let (mp, ml) = emit_binary_slice_with(
                builder,
                args[1],
                ephemeral_bin_slot0,
                &mut get_reg0,
                const_ints,
                ephemeral_pack_u64,
                ctx_ptr,
                ptr_ty,
            );
            let opv = builder.ins().iconst(types::I8, i64::from(op));
            (
                helpers.call_zset_member_bytes(builder, &[ctx_ptr, id, mp, ml, opv]),
                2i64,
            )
        }
        DirectTableOp::AtomicLoadU64
        | DirectTableOp::AtomicStoreU64
        | DirectTableOp::AtomicFetchAddU64
        | DirectTableOp::AtomicArrayLoadU64
        | DirectTableOp::AtomicArrayStoreU64
        | DirectTableOp::AtomicArrayFetchAddU64 => {
            return Err("atomic DirectTableOp handled by inline atomic lowering".into());
        }
    };

    let cur_f = fuel.get(builder);
    let next_f = builder.ins().iadd_imm(cur_f, -fuel_cost);
    fuel.set(builder, next_f);
    let status = builder.inst_results(call)[0];
    let next = builder.create_block();
    builder
        .ins()
        .brif(status, fault_block, &[status], next, &[]);
    builder.switch_to_block(next);

    if let Some(dest) = dest {
        let layout = ShapeLayout::of(&func.kinds[dest.0]).ok_or("unsupported host result")?;
        let discard = matches!(dop, DirectTableOp::PdictPut | DirectTableOp::PdictErase)
            && matches!(func.kinds[dest.0], ValueShape::Result(..))
            && dead_ok_results[dest.0];
        let ret_base = slot_base(builder, ctx_ptr, OFF_RET_SLOTS);
        let vals = layout
            .slots
            .into_iter()
            .enumerate()
            .map(|(i, ty)| {
                if discard && i >= 2 {
                    builder.ins().iconst(ty, 0)
                } else {
                    let raw =
                        builder
                            .ins()
                            .load(types::I64, MemFlags::trusted(), ret_base, 8 * i as i32);
                    unpack_slot_from_i64(builder, raw, ty)
                }
            })
            .collect();
        Ok(Some(vals))
    } else {
        Ok(None)
    }
}

/// Shared $O(1)$ `DispatchTable` + Cranelift `br_table` lowering across both Cranelift backends.
#[allow(clippy::too_many_arguments, clippy::vec_box)]
pub(super) fn lower_int_dispatch_br_table(
    builder: &mut FunctionBuilder,
    plan: &IntDispatchPlan,
    scrutinee_val: ClifVal,
    b_idx: usize,
    mir_blocks: &[Block],
    dispatch_param_slots: &HashMap<usize, StackSlot>,
    dispatch_tables: &mut Vec<Box<DispatchTable>>,
    helpers: &mut RuntimeHelperRefs<'_>,
    ptr_ty: Type,
) {
    if let Some(pf) = &plan.param_fold {
        let table = DispatchTable::new_param(&pf.param_entries);
        let table_ptr_val = (&*table as *const DispatchTable) as usize as i64;
        dispatch_tables.push(table);
        let tbl_ptr = builder.ins().iconst(ptr_ty, table_ptr_val);
        let ss = dispatch_param_slots[&b_idx];
        let out_ptr = builder.ins().stack_addr(ptr_ty, ss, 0);
        let call = helpers.call_dispatch_lookup_params(builder, &[tbl_ptr, scrutinee_val, out_ptr]);
        let hit = builder.inst_results(call)[0];
        builder.ins().brif(
            hit,
            mir_blocks[pf.template_block.0],
            &[],
            mir_blocks[plan.default_block.0],
            &[],
        );
        return;
    }
    let mut key_to_idx: Vec<(u64, u32)> = Vec::with_capacity(plan.entries.len());
    let mut target_calls: Vec<BlockCall> = Vec::with_capacity(plan.entries.len());
    for (i, &(k, tgt)) in plan.entries.iter().enumerate() {
        key_to_idx.push((k, i as u32));
        target_calls.push(BlockCall::new(
            mir_blocks[tgt.0],
            &[],
            &mut builder.func.dfg.value_lists,
        ));
    }
    let default_idx = plan.entries.len() as u32;
    let table = DispatchTable::new(&key_to_idx, default_idx);
    let table_ptr_val = (&*table as *const DispatchTable) as usize as i64;
    dispatch_tables.push(table);
    let tbl_ptr = builder.ins().iconst(ptr_ty, table_ptr_val);
    let call = helpers.call_dispatch_lookup(builder, &[tbl_ptr, scrutinee_val]);
    let idx = builder.inst_results(call)[0];
    let default_call = BlockCall::new(
        mir_blocks[plan.default_block.0],
        &[],
        &mut builder.func.dfg.value_lists,
    );
    let jt = builder.create_jump_table(JumpTableData::new(default_call, &target_calls));
    builder.ins().br_table(idx, jt);
}
