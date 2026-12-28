//! Function, CFG, safepoint, call, and C-ABI trampoline lowering for Cranelift JIT.
#![allow(clippy::type_complexity)]

use std::collections::HashMap;

use cranelift_codegen::ir::condcodes::IntCC;
use cranelift_codegen::ir::{
    types, AbiParam, Block, FuncRef, InstBuilder, MemFlags, StackSlotData, StackSlotKind, Signature, Value as ClifVal,
};
use cranelift_codegen::isa::CallConv;
use cranelift_codegen::Context;
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext, Variable};
use cranelift_jit::JITModule;
use cranelift_module::{FuncId, Linkage, Module};
use celc_mir::nested::{Block as MirBlock, Exit, Function, Op, Reg};
use celc_mir::sum_layout::ValueShape;
use celc_mir::vector_liveness::VectorPlan;

use super::fuel_register::{self, Counter, MeteredImport};
use super::heap_cells::{classify_heap_intrinsic, HeapIntrinsic, CONS_HANDLE_BIT};
use super::ops::{lower_clone_value, lower_op, pack_slot_to_i64, unpack_slot_from_i64};
use super::{
    intern_clone_shape, needs_deep_clone, print_builtin_kind, ShapeLayout, FAULT_DEPTH,
    FAULT_TRAP, OFF_ARG_SLOTS, OFF_BINARY_HEADERS_PTR, OFF_CONS_BYTES_CAP, OFF_CONS_BYTES_LEN,
    OFF_CONS_CELLS_PTR, OFF_FAULT, OFF_HEAP_CELLS_CAP, OFF_HEAP_CELLS_LEN, OFF_HEAP_INLINE_PTR,
    OFF_HEAP_META_PTR, OFF_HEAP_PURE_BASE_LEN, OFF_HEAP_PURE_CAP, OFF_HEAP_PURE_PREFIX, OFF_HOST_CELLS_CAP,
    OFF_SCRATCH_VEC_HANDLE, OFF_SCRATCH_VEC_SLOTS, OFF_SCRATCH_VEC_HANDLE2, OFF_SCRATCH_VEC_SLOTS2, OFF_HOST_CELLS_LEN, OFF_HOST_CELLS_PTR,
    OFF_EXC_CLASS, OFF_EXC_REASON_ATOM, OFF_LIVE_BYTES, OFF_MEMORY_LIMIT, OFF_PEAK_DEPTH, OFF_RET_SLOTS,
    OFF_STACK_FLOOR, OFF_VEC_TMP, FAULT_USER_RAISE,
};

fn declare_runtime_helper(module: &mut JITModule, name: &str, params: &[types::Type], rets: &[types::Type]) -> FuncId {
    let mut sig = module.make_signature();
    for &p in params { sig.params.push(AbiParam::new(p)); }
    for &r in rets { sig.returns.push(AbiParam::new(r)); }
    module.declare_function(name, Linkage::Import, &sig).expect("declare runtime helper")
}

#[allow(dead_code)]
pub(super) struct RuntimeHelperIds {
    ptr_ty: types::Type,
    safepoint: Option<FuncId>,
    grow_stack: Option<FuncId>,
    frem_f32: Option<FuncId>,
    frem_f64: Option<FuncId>,
    print: Option<FuncId>,
    wide_op: Option<FuncId>,
    binary_new: Option<FuncId>,
    binary_clone: Option<FuncId>,
    binary_push: Option<FuncId>,
    binary_push_wide: Option<FuncId>,
    binary_push_float: Option<FuncId>,
    binary_push_pair: Option<FuncId>,
    binary_from_u64: Option<FuncId>,
    binary_from_u64_concat: Option<FuncId>,
    binary_push_u64: Option<FuncId>,
    dispatch_lookup: Option<FuncId>,
    dispatch_lookup_params: Option<FuncId>,
    binary_concat: Option<FuncId>,
    binary_eq: Option<FuncId>,
    binary_slice: Option<FuncId>,
    binary_slice_u64_moved: Option<FuncId>,
    binary_pack_u64: Option<FuncId>,
    binary_from_const: Option<FuncId>,
    binary_concat_const: Option<FuncId>,
    binary_pack_u64_concat_const: Option<FuncId>,
    fill_ephemeral_blob: Option<FuncId>,
    binary_pack_u64_scratch: Option<FuncId>,
    vec_new: Option<FuncId>,
    vec_new_splat: Option<FuncId>,
    vec_clone: Option<FuncId>,
    vec_len: Option<FuncId>,
    vec_cap: Option<FuncId>,
    vec_push1: Option<FuncId>,
    vec_push2: Option<FuncId>,
    vec_push_tmp: Option<FuncId>,
    vec_push_tmp_len: Option<FuncId>,
    vec_set1: Option<FuncId>,
    vec_set_tmp: Option<FuncId>,
    vec_insert1: Option<FuncId>,
    vec_insert_tmp: Option<FuncId>,
    vec_eq: Option<FuncId>,
    json_eq: Option<FuncId>,
    vec_slice: Option<FuncId>,
    slice_from_vec: Option<FuncId>,
    slice_eq: Option<FuncId>,
    vec_from: Option<FuncId>,
    vec_from_slice: Option<FuncId>,
    vec_from_inline_tmp: Option<FuncId>,
    vec_clear: Option<FuncId>,
    vec_reserve: Option<FuncId>,
    vec_extend: Option<FuncId>,
    vec_extend_slice: Option<FuncId>,
    vec_truncate: Option<FuncId>,
    vec_reverse: Option<FuncId>,
    vec_swap: Option<FuncId>,
    vec_pop: Option<FuncId>,
    vec_remove: Option<FuncId>,
    map_string_key: Option<FuncId>,
    map_key_to_text: Option<FuncId>,
    map_new: Option<FuncId>,
    map_clone: Option<FuncId>,
    map_len: Option<FuncId>,
    map_at: Option<FuncId>,
    map_put1: Option<FuncId>,
    map_get1: Option<FuncId>,
    map_get_text1: Option<FuncId>,
    map_get_text_tmp: Option<FuncId>,
    map_get_concat_text1: Option<FuncId>,
    map_get_concat_text_tmp: Option<FuncId>,
    map_remove1: Option<FuncId>,
    map_remove_text1: Option<FuncId>,
    map_remove_text_tmp: Option<FuncId>,
    map_put_1x2: Option<FuncId>,
    map_put_tmp: Option<FuncId>,
    map_get_tmp: Option<FuncId>,
    map_remove_tmp: Option<FuncId>,
    map_eq: Option<FuncId>,
    text_clone: Option<FuncId>,
    text_len: Option<FuncId>,
    text_eq: Option<FuncId>,
    text_append_word: Option<FuncId>,
    text_concat: Option<FuncId>,
    text_slice: Option<FuncId>,
    text_splice: Option<FuncId>,
    text_truncate: Option<FuncId>,
    text_query: Option<FuncId>,
    heap_pack: Option<FuncId>,
    cons_pack: Option<FuncId>,
    heap_rewind: Option<FuncId>,
    binary_mark: Option<FuncId>,
    vec_map_mark: Option<FuncId>,
    binary_rewind: Option<FuncId>,
    text_mark: Option<FuncId>,
    text_rewind: Option<FuncId>,
    loop_arena_rewind: Option<FuncId>,
    host_heap: Option<FuncId>,
    host_call: Option<FuncId>,
    pdict_get_bytes: Option<FuncId>,
    pdict_put_bytes: Option<FuncId>,
    pdict_erase_bytes: Option<FuncId>,
    table_get_bytes: Option<FuncId>,
    table_put_bytes: Option<FuncId>,
    table_remove_bytes: Option<FuncId>,
    ordered_first_bytes: Option<FuncId>,
    ordered_next_bytes: Option<FuncId>,
    ordered_walk_u64_bytes: Option<FuncId>,
    atomic_u64: Option<FuncId>,
    ets_insert_u64_4: Option<FuncId>,
    ets_lookup_element_u64: Option<FuncId>,
    ets_update_counter_u64: Option<FuncId>,
    ets_update_element_u64: Option<FuncId>,
    ets_member_u64: Option<FuncId>,
    ets_delete_u64: Option<FuncId>,
    pterm_get_bytes: Option<FuncId>,
    pterm_get_len_bytes: Option<FuncId>,
    pterm_get_u64_bytes: Option<FuncId>,
    term_box_fast: Option<FuncId>,
    term_unbox_fast: Option<FuncId>,
    pterm_put_bytes: Option<FuncId>,
    pterm_erase_bytes: Option<FuncId>,
    atomic_array_u64: Option<FuncId>,
    pdict_get_u64_bytes: Option<FuncId>,
    pdict_get_k8_u64: Option<FuncId>,
    pdict_put_k8_v8_discard: Option<FuncId>,
    pdict_erase_k8_discard: Option<FuncId>,
    table_get_u64_bytes: Option<FuncId>,
    cache_get_bytes: Option<FuncId>,
    cache_get_u64_bytes: Option<FuncId>,
    cache_put_bytes: Option<FuncId>,
    cache_key_op_bytes: Option<FuncId>,
    bag_kv_bytes: Option<FuncId>,
    zset_score_bytes: Option<FuncId>,
    zset_member_bytes: Option<FuncId>,
    table_get_len_bytes: Option<FuncId>,
    heap_unpack: Option<FuncId>,
    deep_clone: Option<FuncId>,
    codec: Option<FuncId>,
    value_codec: Option<FuncId>,
    vec_ensure_owned_inplace: Option<FuncId>,
    loop_arena_mark8: Option<FuncId>,
    loop_arena_rewind8: Option<FuncId>,
    exc_raise: Option<FuncId>,
    classify_fault: Option<FuncId>,
    exc_saved_trace: Option<FuncId>,
    exc_trace: Option<FuncId>,
    exc_restore_saved: Option<FuncId>,
}

#[allow(dead_code)]
impl RuntimeHelperIds {
    pub(super) fn new(ptr_ty: types::Type) -> Self {
        Self {
            ptr_ty,
            safepoint: None,
            grow_stack: None,
            frem_f32: None,
            frem_f64: None,
            print: None,
            wide_op: None,
            binary_new: None,
            binary_clone: None,
            binary_push: None,
            binary_push_wide: None,
            binary_push_float: None,
            binary_push_pair: None,
            binary_from_u64: None,
            binary_from_u64_concat: None,
            binary_push_u64: None,
            dispatch_lookup: None,
            dispatch_lookup_params: None,
            binary_concat: None,
            binary_eq: None,
            binary_slice: None,
            binary_slice_u64_moved: None,
            binary_pack_u64: None,
            binary_from_const: None,
            binary_concat_const: None,
            binary_pack_u64_concat_const: None,
            fill_ephemeral_blob: None,
            binary_pack_u64_scratch: None,
            vec_new: None,
            vec_new_splat: None,
            vec_clone: None,
            vec_len: None,
            vec_cap: None,
            vec_push1: None,
            vec_push2: None,
            vec_push_tmp: None,
            vec_push_tmp_len: None,
            vec_set1: None,
            vec_set_tmp: None,
            vec_insert1: None,
            vec_insert_tmp: None,
            vec_eq: None,
            json_eq: None,
            vec_slice: None,
            slice_from_vec: None,
            slice_eq: None,
            vec_from: None,
            vec_from_slice: None,
            vec_from_inline_tmp: None,
            vec_clear: None,
            vec_reserve: None,
            vec_extend: None,
            vec_extend_slice: None,
            vec_truncate: None,
            vec_reverse: None,
            vec_swap: None,
            vec_pop: None,
            vec_remove: None,
            map_string_key: None,
            map_key_to_text: None,
            map_new: None,
            map_clone: None,
            map_len: None,
            map_at: None,
            map_put1: None,
            map_get1: None,
            map_get_text1: None,
            map_get_text_tmp: None,
            map_get_concat_text1: None,
            map_get_concat_text_tmp: None,
            map_remove1: None,
            map_remove_text1: None,
            map_remove_text_tmp: None,
            map_put_1x2: None,
            map_put_tmp: None,
            map_get_tmp: None,
            map_remove_tmp: None,
            map_eq: None,
            text_clone: None,
            text_len: None,
            text_eq: None,
            text_append_word: None,
            text_concat: None,
            text_slice: None,
            text_splice: None,
            text_truncate: None,
            text_query: None,
            heap_pack: None,
            cons_pack: None,
            heap_rewind: None,
            binary_mark: None,
            vec_map_mark: None,
            binary_rewind: None,
            text_mark: None,
            text_rewind: None,
            loop_arena_rewind: None,
            host_heap: None,
            host_call: None,
            pdict_get_bytes: None,
            pdict_put_bytes: None,
            pdict_erase_bytes: None,
            table_get_bytes: None,
            table_put_bytes: None,
            table_remove_bytes: None,
            ordered_first_bytes: None,
            ordered_next_bytes: None,
            ordered_walk_u64_bytes: None,
            atomic_u64: None,
            ets_insert_u64_4: None,
            ets_lookup_element_u64: None,
            ets_update_counter_u64: None,
            ets_update_element_u64: None,
            ets_member_u64: None,
            ets_delete_u64: None,
            pterm_get_bytes: None,
            pterm_get_len_bytes: None,
            pterm_get_u64_bytes: None,
            term_box_fast: None,
            term_unbox_fast: None,
            pterm_put_bytes: None,
            pterm_erase_bytes: None,
            atomic_array_u64: None,
            pdict_get_u64_bytes: None,
            pdict_get_k8_u64: None,
            pdict_put_k8_v8_discard: None,
            pdict_erase_k8_discard: None,
            table_get_u64_bytes: None,
            cache_get_bytes: None,
            cache_get_u64_bytes: None,
            cache_put_bytes: None,
            cache_key_op_bytes: None,
            bag_kv_bytes: None,
            zset_score_bytes: None,
            zset_member_bytes: None,
            table_get_len_bytes: None,
            heap_unpack: None,
            deep_clone: None,
            codec: None,
            value_codec: None,
            vec_ensure_owned_inplace: None,
            loop_arena_mark8: None,
            loop_arena_rewind8: None,
            exc_raise: None,
            classify_fault: None,
            exc_saved_trace: None,
            exc_trace: None,
            exc_restore_saved: None,
        }
    }
    fn id_exc_raise(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.exc_raise.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_exc_raise", &[ptr_ty, types::I64, types::I64], &[]))
    }
    fn id_classify_fault(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.classify_fault.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_classify_fault", &[ptr_ty, types::I8], &[types::I8]))
    }
    fn id_exc_saved_trace(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.exc_saved_trace.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_exc_saved_trace", &[ptr_ty], &[types::I64]))
    }
    fn id_exc_trace(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.exc_trace.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_exc_trace", &[ptr_ty], &[types::I64]))
    }
    fn id_exc_restore_saved(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.exc_restore_saved.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_exc_restore_saved", &[ptr_ty, types::I64, types::I64, types::I64], &[]))
    }
    fn id_safepoint(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.safepoint.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_safepoint", &[ptr_ty], &[types::I8]))
    }
    fn id_grow_stack(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.grow_stack.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_grow_stack", &[ptr_ty, types::I64, ptr_ty], &[types::I32]))
    }
    fn id_frem_f32(&mut self, module: &mut JITModule) -> FuncId {
        *self.frem_f32.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_frem_f32", &[types::F32, types::F32], &[types::F32]))
    }
    fn id_frem_f64(&mut self, module: &mut JITModule) -> FuncId {
        *self.frem_f64.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_frem_f64", &[types::F64, types::F64], &[types::F64]))
    }
    fn id_print(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.print.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_print", &[ptr_ty, types::I8, types::I64], &[]))
    }
    fn id_wide_op(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.wide_op.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_wide_op", &[ptr_ty, types::I32, types::I64, types::I64, types::I64, types::I64], &[types::I8]))
    }
    fn id_binary_new(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.binary_new.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_binary_new", &[ptr_ty], &[types::I64]))
    }
    fn id_binary_clone(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.binary_clone.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_binary_clone", &[ptr_ty, types::I64], &[types::I64]))
    }
    fn id_binary_push(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.binary_push.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_binary_push", &[ptr_ty, types::I64, types::I64, types::I8, types::I8], &[types::I64]))
    }
    fn id_binary_push_wide(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.binary_push_wide.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_binary_push_wide", &[ptr_ty, types::I64, types::I64, types::I64, types::I8, types::I8], &[types::I64]))
    }
    fn id_binary_push_float(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.binary_push_float.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_binary_push_float", &[ptr_ty, types::I64, types::I64, types::I8, types::I8], &[types::I64]))
    }
    fn id_binary_push_pair(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.binary_push_pair.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_binary_push_pair", &[ptr_ty, types::I64, types::I64, types::I64], &[types::I64]))
    }
    fn id_binary_from_u64(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.binary_from_u64.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_binary_from_u64", &[ptr_ty, types::I64, types::I8], &[types::I64]))
    }
    fn id_binary_from_u64_concat(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.binary_from_u64_concat.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_binary_from_u64_concat", &[ptr_ty, types::I64, types::I8, types::I64], &[types::I64]))
    }
    fn id_binary_push_u64(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.binary_push_u64.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_binary_push_u64", &[ptr_ty, types::I64, types::I64, types::I8], &[types::I64]))
    }
    fn id_dispatch_lookup(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.dispatch_lookup.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_dispatch_lookup", &[ptr_ty, types::I64], &[types::I32]))
    }
    fn id_dispatch_lookup_params(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.dispatch_lookup_params.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_dispatch_lookup_params", &[ptr_ty, types::I64, ptr_ty], &[types::I8]))
    }
    fn id_binary_concat(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.binary_concat.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_binary_concat", &[ptr_ty, types::I64, types::I64, types::I8], &[types::I64]))
    }
    fn id_binary_eq(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.binary_eq.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_binary_eq", &[ptr_ty, types::I64, types::I64], &[types::I8]))
    }
    fn id_binary_slice(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.binary_slice.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_binary_slice", &[ptr_ty, types::I64, types::I64, types::I8, types::I64, types::I8, types::I8], &[types::I64]))
    }
    fn id_binary_slice_u64_moved(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.binary_slice_u64_moved.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_binary_slice_u64_moved", &[ptr_ty, types::I64, types::I64, types::I64], &[types::I64]))
    }
    fn id_binary_pack_u64(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.binary_pack_u64.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_binary_pack_u64", &[ptr_ty, types::I64, types::I8], &[types::I64]))
    }
    fn id_binary_from_const(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.binary_from_const.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_binary_from_const", &[ptr_ty, types::I64], &[types::I64]))
    }
    fn id_binary_concat_const(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.binary_concat_const.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_binary_concat_const", &[ptr_ty, types::I64, types::I64, types::I8], &[types::I64]))
    }
    fn id_binary_pack_u64_concat_const(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.binary_pack_u64_concat_const.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_binary_pack_u64_concat_const", &[ptr_ty, types::I64, types::I8, types::I64], &[types::I64]))
    }
    fn id_fill_ephemeral_blob(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.fill_ephemeral_blob.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_fill_ephemeral_blob", &[ptr_ty, types::I8, types::I64, types::I8, types::I64], &[ptr_ty]))
    }
    fn id_binary_pack_u64_scratch(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.binary_pack_u64_scratch.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_binary_pack_u64_scratch", &[ptr_ty, types::I8, types::I64, types::I8], &[types::I64]))
    }
    fn id_vec_new(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.vec_new.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_vec_new", &[ptr_ty, types::I32, types::I64, types::I64, types::I8, types::I32], &[types::I64]))
    }
    fn id_vec_new_splat(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.vec_new_splat.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_vec_new_splat", &[ptr_ty, types::I32, types::I64, types::I64, types::I32], &[types::I64]))
    }
    fn id_vec_clone(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.vec_clone.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_vec_clone", &[ptr_ty, types::I64], &[types::I64]))
    }
    fn id_vec_len(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.vec_len.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_vec_len", &[ptr_ty, types::I64], &[types::I64]))
    }
    fn id_vec_cap(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.vec_cap.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_vec_cap", &[ptr_ty, types::I64], &[types::I64]))
    }
    fn id_vec_push1(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.vec_push1.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_vec_push1", &[ptr_ty, types::I64, types::I64, types::I8], &[types::I64]))
    }
    fn id_vec_push2(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.vec_push2.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_vec_push2", &[ptr_ty, types::I64, types::I64, types::I64, types::I8], &[types::I64]))
    }
    fn id_vec_push_tmp(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.vec_push_tmp.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_vec_push_tmp", &[ptr_ty, types::I64, types::I8], &[types::I64]))
    }
    fn id_vec_push_tmp_len(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.vec_push_tmp_len.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_vec_push_tmp_len", &[ptr_ty, types::I64], &[types::I64]))
    }
    fn id_vec_set1(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.vec_set1.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_vec_set1", &[ptr_ty, types::I64, types::I64, types::I8, types::I64, types::I8], &[types::I64]))
    }
    fn id_vec_set_tmp(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.vec_set_tmp.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_vec_set_tmp", &[ptr_ty, types::I64, types::I64, types::I8, types::I8], &[types::I64]))
    }
    fn id_vec_insert1(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.vec_insert1.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_vec_insert1", &[ptr_ty, types::I64, types::I64, types::I8, types::I64, types::I8], &[types::I64]))
    }
    fn id_vec_insert_tmp(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.vec_insert_tmp.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_vec_insert_tmp", &[ptr_ty, types::I64, types::I64, types::I8, types::I8], &[types::I64]))
    }
    fn id_vec_eq(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.vec_eq.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_vec_eq", &[ptr_ty, types::I64, types::I64, types::I32], &[types::I8]))
    }
    fn id_json_eq(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.json_eq.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_json_eq", &[ptr_ty, types::I64, types::I64], &[types::I8]))
    }
    fn id_vec_slice(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.vec_slice.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_vec_slice", &[ptr_ty, types::I64, types::I64, types::I8, types::I64, types::I8, types::I32], &[types::I64]))
    }
    fn id_slice_from_vec(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.slice_from_vec.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_slice_from_vec", &[ptr_ty, types::I64, types::I64, types::I8, types::I64, types::I8, types::I32, types::I8], &[types::I64]))
    }
    fn id_slice_eq(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.slice_eq.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_slice_eq", &[ptr_ty, types::I64, types::I64, types::I64, types::I64, types::I32], &[types::I8]))
    }
    fn id_vec_from(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.vec_from.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_vec_from", &[ptr_ty, types::I64, types::I64, types::I32], &[types::I64]))
    }
    fn id_vec_from_slice(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.vec_from_slice.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_vec_from_slice", &[ptr_ty, types::I64, types::I64, types::I64, types::I32, types::I32], &[types::I64]))
    }
    fn id_vec_from_inline_tmp(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.vec_from_inline_tmp.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_vec_from_inline_tmp", &[ptr_ty, types::I32, types::I64, types::I64, types::I32, types::I8], &[types::I64]))
    }
    fn id_vec_clear(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.vec_clear.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_vec_clear", &[ptr_ty, types::I64, types::I8, types::I8], &[types::I64]))
    }
    fn id_vec_reserve(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.vec_reserve.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_vec_reserve", &[ptr_ty, types::I64, types::I64, types::I8, types::I8], &[types::I64]))
    }
    fn id_vec_extend(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.vec_extend.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_vec_extend", &[ptr_ty, types::I64, types::I64, types::I8, types::I32], &[types::I64]))
    }
    fn id_vec_extend_slice(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.vec_extend_slice.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_vec_extend_slice", &[ptr_ty, types::I64, types::I64, types::I64, types::I8, types::I32], &[types::I64]))
    }
    fn id_vec_truncate(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.vec_truncate.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_vec_truncate", &[ptr_ty, types::I64, types::I64, types::I8, types::I8], &[types::I64]))
    }
    fn id_vec_reverse(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.vec_reverse.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_vec_reverse", &[ptr_ty, types::I64, types::I8], &[types::I64]))
    }
    fn id_vec_swap(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.vec_swap.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_vec_swap", &[ptr_ty, types::I64, types::I64, types::I8, types::I64, types::I8, types::I8], &[types::I64]))
    }
    fn id_vec_pop(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.vec_pop.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_vec_pop", &[ptr_ty, types::I64, types::I8], &[types::I64]))
    }
    fn id_vec_remove(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.vec_remove.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_vec_remove", &[ptr_ty, types::I64, types::I64, types::I8, types::I8], &[types::I64]))
    }
    fn id_map_string_key(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.map_string_key.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_map_string_key", &[ptr_ty, types::I64, types::I8], &[types::I64]))
    }
    fn id_map_key_to_text(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.map_key_to_text.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_map_key_to_text", &[ptr_ty, types::I64], &[types::I64]))
    }
    fn id_map_new(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.map_new.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_map_new", &[ptr_ty, types::I32, types::I32, types::I64, types::I32], &[types::I64]))
    }
    fn id_map_clone(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.map_clone.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_map_clone", &[ptr_ty, types::I64], &[types::I64]))
    }
    fn id_map_len(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.map_len.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_map_len", &[ptr_ty, types::I64], &[types::I64]))
    }
    fn id_map_at(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.map_at.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_map_at", &[ptr_ty, types::I64, types::I64, types::I8], &[]))
    }
    fn id_map_put1(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.map_put1.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_map_put1", &[ptr_ty, types::I64, types::I64, types::I64, types::I8], &[types::I64]))
    }
    fn id_map_get1(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.map_get1.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_map_get1", &[ptr_ty, types::I64, types::I64], &[types::I8]))
    }
    fn id_map_get_text1(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.map_get_text1.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_map_get_text1", &[ptr_ty, types::I64, types::I64], &[types::I8]))
    }
    fn id_map_get_text_tmp(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.map_get_text_tmp.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_map_get_text_tmp", &[ptr_ty, types::I64, types::I64], &[types::I8]))
    }
    fn id_map_get_concat_text1(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.map_get_concat_text1.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_map_get_concat_text1", &[ptr_ty, types::I64, types::I64, types::I64], &[types::I8]))
    }
    fn id_map_get_concat_text_tmp(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.map_get_concat_text_tmp.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_map_get_concat_text_tmp", &[ptr_ty, types::I64, types::I64, types::I64], &[types::I8]))
    }
    fn id_map_remove1(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.map_remove1.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_map_remove1", &[ptr_ty, types::I64, types::I64, types::I8], &[types::I64]))
    }
    fn id_map_remove_text1(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.map_remove_text1.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_map_remove_text1", &[ptr_ty, types::I64, types::I64, types::I8], &[types::I64]))
    }
    fn id_map_remove_text_tmp(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.map_remove_text_tmp.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_map_remove_text_tmp", &[ptr_ty, types::I64, types::I64, types::I8], &[types::I64]))
    }
    fn id_map_put_1x2(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.map_put_1x2.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_map_put_1x2", &[ptr_ty, types::I64, types::I8, types::I64, types::I64, types::I64], &[types::I64]))
    }
    fn id_map_put_tmp(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.map_put_tmp.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_map_put_tmp", &[ptr_ty, types::I64, types::I8], &[types::I64]))
    }
    fn id_map_get_tmp(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.map_get_tmp.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_map_get_tmp", &[ptr_ty, types::I64], &[types::I8]))
    }
    fn id_map_remove_tmp(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.map_remove_tmp.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_map_remove_tmp", &[ptr_ty, types::I64, types::I8], &[types::I64]))
    }
    fn id_map_eq(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.map_eq.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_map_eq", &[ptr_ty, types::I64, types::I64, types::I32], &[types::I8]))
    }
    fn id_text_clone(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.text_clone.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_text_clone", &[ptr_ty, types::I64], &[types::I64]))
    }
    fn id_text_len(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.text_len.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_text_len", &[ptr_ty, types::I64], &[types::I64]))
    }
    fn id_text_eq(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.text_eq.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_text_eq", &[ptr_ty, types::I64, types::I64], &[types::I8]))
    }
    fn id_text_append_word(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.text_append_word.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_text_append_word", &[ptr_ty, types::I64, types::I64, types::I8], &[types::I64]))
    }
    fn id_text_concat(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.text_concat.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_text_concat", &[ptr_ty, types::I64, types::I64, types::I8, types::I8], &[types::I64]))
    }
    fn id_text_slice(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.text_slice.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_text_slice", &[ptr_ty, types::I64, types::I64, types::I8, types::I64, types::I8], &[types::I64]))
    }
    fn id_text_splice(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.text_splice.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_text_splice", &[ptr_ty, types::I64, types::I64, types::I8, types::I64, types::I8, types::I64], &[types::I64]))
    }
    fn id_text_truncate(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.text_truncate.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_text_truncate", &[ptr_ty, types::I64, types::I64, types::I8], &[types::I64]))
    }
    fn id_text_query(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.text_query.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_text_query", &[ptr_ty, types::I64, types::I64, types::I8], &[types::I8]))
    }
    fn id_heap_pack(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.heap_pack.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_heap_pack", &[ptr_ty, types::I32, types::I8], &[types::I64]))
    }
    fn id_cons_pack(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.cons_pack.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_cons_pack", &[ptr_ty, types::I64, types::I64], &[types::I64]))
    }
    fn id_heap_rewind(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.heap_rewind.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_heap_rewind", &[ptr_ty, types::I64, types::I64], &[]))
    }
    fn id_binary_mark(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.binary_mark.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_binary_mark", &[ptr_ty], &[types::I64]))
    }
    fn id_vec_map_mark(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.vec_map_mark.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_vec_map_mark", &[ptr_ty], &[types::I64]))
    }
    fn id_binary_rewind(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.binary_rewind.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_binary_rewind", &[ptr_ty, types::I64, types::I64, types::I64], &[]))
    }
    fn id_text_mark(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.text_mark.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_text_mark", &[ptr_ty], &[types::I64]))
    }
    fn id_text_rewind(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.text_rewind.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_text_rewind", &[ptr_ty, types::I64], &[]))
    }
    fn id_loop_arena_rewind(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.loop_arena_rewind.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_loop_arena_rewind", &[ptr_ty, types::I64, types::I64, types::I64], &[]))
    }
    fn id_vec_ensure_owned_inplace(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.vec_ensure_owned_inplace.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_vec_ensure_owned_inplace", &[ptr_ty, types::I64], &[]))
    }
    fn id_loop_arena_mark8(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.loop_arena_mark8.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_loop_arena_mark8", &[ptr_ty, ptr_ty], &[]))
    }
    fn id_loop_arena_rewind8(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.loop_arena_rewind8.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_loop_arena_rewind8", &[ptr_ty, ptr_ty], &[]))
    }
    fn id_host_heap(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.host_heap.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_host_heap", &[ptr_ty, types::I32], &[types::I8]))
    }
    fn id_host_call(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.host_call.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_host_call", &[ptr_ty, types::I32], &[types::I8]))
    }
    fn id_pdict_get_bytes(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.pdict_get_bytes.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_pdict_get_bytes", &[ptr_ty, ptr_ty, ptr_ty], &[types::I8]))
    }
    fn id_pdict_put_bytes(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.pdict_put_bytes.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_pdict_put_bytes", &[ptr_ty, ptr_ty, ptr_ty, ptr_ty, ptr_ty, types::I8], &[types::I8]))
    }
    fn id_pdict_erase_bytes(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.pdict_erase_bytes.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_pdict_erase_bytes", &[ptr_ty, ptr_ty, ptr_ty, types::I8], &[types::I8]))
    }
    fn id_table_get_bytes(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.table_get_bytes.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_table_get_bytes", &[ptr_ty, types::I64, ptr_ty, ptr_ty, types::I8], &[types::I8]))
    }
    fn id_table_put_bytes(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.table_put_bytes.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_table_put_bytes", &[ptr_ty, types::I64, ptr_ty, ptr_ty, ptr_ty, ptr_ty, types::I8], &[types::I8]))
    }
    fn id_table_remove_bytes(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.table_remove_bytes.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_table_remove_bytes", &[ptr_ty, types::I64, ptr_ty, ptr_ty, types::I8], &[types::I8]))
    }
    fn id_ordered_first_bytes(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.ordered_first_bytes.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_ordered_first_bytes", &[ptr_ty, types::I64, types::I8], &[types::I8]))
    }
    fn id_ordered_next_bytes(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.ordered_next_bytes.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_ordered_next_bytes", &[ptr_ty, types::I64, ptr_ty, ptr_ty, types::I8], &[types::I8]))
    }
    fn id_ordered_walk_u64_bytes(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.ordered_walk_u64_bytes.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_ordered_walk_u64_bytes", &[ptr_ty, types::I64, ptr_ty, ptr_ty, types::I8, types::I64], &[types::I8]))
    }
    fn id_atomic_u64(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.atomic_u64.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_atomic_u64", &[ptr_ty, types::I8, types::I64, types::I64], &[types::I8]))
    }
    fn id_ets_insert_u64_4(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = module.target_config().pointer_type();
        *self.ets_insert_u64_4.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_ets_insert_u64_4", &[ptr_ty, types::I64, types::I64, types::I64, types::I64, types::I64], &[types::I8]))
    }
    fn id_ets_lookup_element_u64(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = module.target_config().pointer_type();
        *self.ets_lookup_element_u64.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_ets_lookup_element_u64", &[ptr_ty, types::I64, types::I64, types::I64], &[types::I8]))
    }
    fn id_ets_update_counter_u64(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = module.target_config().pointer_type();
        *self.ets_update_counter_u64.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_ets_update_counter_u64", &[ptr_ty, types::I64, types::I64, types::I64, types::I64], &[types::I8]))
    }
    fn id_ets_update_element_u64(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = module.target_config().pointer_type();
        *self.ets_update_element_u64.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_ets_update_element_u64", &[ptr_ty, types::I64, types::I64, types::I64, types::I64], &[types::I8]))
    }
    fn id_ets_member_u64(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = module.target_config().pointer_type();
        *self.ets_member_u64.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_ets_member_u64", &[ptr_ty, types::I64, types::I64], &[types::I8]))
    }
    fn id_ets_delete_u64(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = module.target_config().pointer_type();
        *self.ets_delete_u64.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_ets_delete_u64", &[ptr_ty, types::I64, types::I64], &[types::I8]))
    }
    fn id_pterm_get_bytes(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.pterm_get_bytes.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_pterm_get_bytes", &[ptr_ty, ptr_ty, ptr_ty], &[types::I8]))
    }
    fn id_pterm_get_len_bytes(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.pterm_get_len_bytes.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_pterm_get_len_bytes", &[ptr_ty, ptr_ty, ptr_ty], &[types::I8]))
    }
    fn id_term_box_fast(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.term_box_fast.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_term_box_fast", &[ptr_ty, types::I32, types::I64, types::I64, types::I64], &[types::I64]))
    }
    fn id_term_unbox_fast(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.term_unbox_fast.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_term_unbox_fast", &[ptr_ty, types::I32, types::I64, types::I8], &[types::I8]))
    }
    fn id_pterm_get_u64_bytes(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.pterm_get_u64_bytes.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_pterm_get_u64_bytes", &[ptr_ty, ptr_ty, ptr_ty, types::I8], &[types::I8]))
    }
    fn id_pterm_put_bytes(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.pterm_put_bytes.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_pterm_put_bytes", &[ptr_ty, ptr_ty, ptr_ty, ptr_ty, ptr_ty], &[types::I8]))
    }
    fn id_pterm_erase_bytes(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.pterm_erase_bytes.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_pterm_erase_bytes", &[ptr_ty, ptr_ty, ptr_ty], &[types::I8]))
    }
    fn id_atomic_array_u64(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.atomic_array_u64.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_atomic_array_u64", &[ptr_ty, types::I8, types::I64, types::I64, types::I64], &[types::I8]))
    }
    fn id_pdict_get_u64_bytes(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.pdict_get_u64_bytes.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_pdict_get_u64_bytes", &[ptr_ty, ptr_ty, ptr_ty, types::I8], &[types::I8]))
    }
    fn id_pdict_get_k8_u64(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.pdict_get_k8_u64.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_pdict_get_k8_u64", &[ptr_ty, types::I64, types::I8], &[types::I8]))
    }
    fn id_pdict_put_k8_v8_discard(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.pdict_put_k8_v8_discard.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_pdict_put_k8_v8_discard", &[ptr_ty, types::I64, types::I64], &[types::I8]))
    }
    fn id_pdict_erase_k8_discard(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.pdict_erase_k8_discard.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_pdict_erase_k8_discard", &[ptr_ty, types::I64], &[types::I8]))
    }
    fn id_table_get_len_bytes(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.table_get_len_bytes.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_table_get_len_bytes", &[ptr_ty, types::I64, ptr_ty, ptr_ty, types::I8], &[types::I8]))
    }
    fn id_table_get_u64_bytes(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.table_get_u64_bytes.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_table_get_u64_bytes", &[ptr_ty, types::I64, ptr_ty, ptr_ty, types::I8], &[types::I8]))
    }
    fn id_cache_get_bytes(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.cache_get_bytes.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_cache_get_bytes", &[ptr_ty, types::I64, ptr_ty, ptr_ty], &[types::I8]))
    }
    fn id_cache_get_u64_bytes(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.cache_get_u64_bytes.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_cache_get_u64_bytes", &[ptr_ty, types::I64, ptr_ty, ptr_ty, types::I8], &[types::I8]))
    }
    fn id_cache_put_bytes(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.cache_put_bytes.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_cache_put_bytes", &[ptr_ty, types::I64, ptr_ty, ptr_ty, ptr_ty, ptr_ty, types::I64, types::I8], &[types::I8]))
    }
    fn id_cache_key_op_bytes(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.cache_key_op_bytes.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_cache_key_op_bytes", &[ptr_ty, types::I64, ptr_ty, ptr_ty, types::I8], &[types::I8]))
    }
    fn id_bag_kv_bytes(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.bag_kv_bytes.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_bag_kv_bytes", &[ptr_ty, types::I64, ptr_ty, ptr_ty, ptr_ty, ptr_ty, types::I8], &[types::I8]))
    }
    fn id_zset_score_bytes(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.zset_score_bytes.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_zset_score_bytes", &[ptr_ty, types::I64, ptr_ty, ptr_ty, types::I64, types::I8], &[types::I8]))
    }
    fn id_zset_member_bytes(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.zset_member_bytes.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_zset_member_bytes", &[ptr_ty, types::I64, ptr_ty, ptr_ty, types::I8], &[types::I8]))
    }
    fn id_heap_unpack(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.heap_unpack.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_heap_unpack", &[ptr_ty, types::I64, types::I8, types::I32], &[types::I8]))
    }
    fn id_deep_clone(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.deep_clone.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_deep_clone", &[ptr_ty, types::I32], &[]))
    }
    fn id_codec(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.codec.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_codec", &[ptr_ty, types::I32, types::I64], &[types::I8]))
    }
    fn id_value_codec(&mut self, module: &mut JITModule) -> FuncId {
        let ptr_ty = self.ptr_ty;
        *self.value_codec.get_or_insert_with(|| declare_runtime_helper(module, "cel_jit_value_codec", &[ptr_ty, types::I32], &[types::I8]))
    }
    pub(super) fn grow_stack_in_func(&mut self, module: &mut JITModule, func: &mut cranelift_codegen::ir::Function, fuel: Counter) -> MeteredImport {
        let id = self.id_grow_stack(module);
        MeteredImport::new(module.declare_func_in_func(id, func), fuel)
    }
}

#[allow(dead_code)]
pub(super) struct RuntimeHelperRefs<'a> {
    module: &'a mut JITModule,
    ids: &'a mut RuntimeHelperIds,
    fuel: Counter,
    pub safepoint: MeteredImport,
    frem_f32: Option<FuncRef>,
    frem_f64: Option<FuncRef>,
    print: Option<FuncRef>,
    wide_op: Option<FuncRef>,
    binary_new: Option<FuncRef>,
    binary_clone: Option<FuncRef>,
    binary_push: Option<FuncRef>,
    binary_push_wide: Option<FuncRef>,
    binary_push_float: Option<FuncRef>,
    binary_push_pair: Option<FuncRef>,
    binary_from_u64: Option<FuncRef>,
    binary_from_u64_concat: Option<FuncRef>,
    binary_push_u64: Option<FuncRef>,
    dispatch_lookup: Option<FuncRef>,
    dispatch_lookup_params: Option<FuncRef>,
    binary_concat: Option<FuncRef>,
    binary_eq: Option<FuncRef>,
    binary_slice: Option<FuncRef>,
    binary_slice_u64_moved: Option<FuncRef>,
    binary_pack_u64: Option<FuncRef>,
    binary_from_const: Option<FuncRef>,
    binary_concat_const: Option<FuncRef>,
    binary_pack_u64_concat_const: Option<FuncRef>,
    fill_ephemeral_blob: Option<FuncRef>,
    binary_pack_u64_scratch: Option<FuncRef>,
    vec_new: Option<FuncRef>,
    vec_new_splat: Option<FuncRef>,
    vec_clone: Option<FuncRef>,
    vec_len: Option<FuncRef>,
    vec_cap: Option<FuncRef>,
    vec_push1: Option<FuncRef>,
    vec_push2: Option<FuncRef>,
    vec_push_tmp: Option<FuncRef>,
    vec_push_tmp_len: Option<FuncRef>,
    vec_set1: Option<FuncRef>,
    vec_set_tmp: Option<FuncRef>,
    vec_insert1: Option<FuncRef>,
    vec_insert_tmp: Option<FuncRef>,
    vec_eq: Option<FuncRef>,
    json_eq: Option<FuncRef>,
    vec_slice: Option<FuncRef>,
    slice_from_vec: Option<FuncRef>,
    slice_eq: Option<FuncRef>,
    vec_from: Option<FuncRef>,
    vec_from_slice: Option<FuncRef>,
    vec_from_inline_tmp: Option<FuncRef>,
    vec_clear: Option<FuncRef>,
    vec_reserve: Option<FuncRef>,
    vec_extend: Option<FuncRef>,
    vec_extend_slice: Option<FuncRef>,
    vec_truncate: Option<FuncRef>,
    vec_reverse: Option<FuncRef>,
    vec_swap: Option<FuncRef>,
    vec_pop: Option<FuncRef>,
    vec_remove: Option<FuncRef>,
    map_string_key: Option<FuncRef>,
    map_key_to_text: Option<FuncRef>,
    map_new: Option<FuncRef>,
    map_clone: Option<FuncRef>,
    map_len: Option<FuncRef>,
    map_at: Option<FuncRef>,
    map_put1: Option<FuncRef>,
    map_get1: Option<FuncRef>,
    map_get_text1: Option<FuncRef>,
    map_get_text_tmp: Option<FuncRef>,
    map_get_concat_text1: Option<FuncRef>,
    map_get_concat_text_tmp: Option<FuncRef>,
    map_remove1: Option<FuncRef>,
    map_remove_text1: Option<FuncRef>,
    map_remove_text_tmp: Option<FuncRef>,
    map_put_1x2: Option<FuncRef>,
    map_put_tmp: Option<FuncRef>,
    map_get_tmp: Option<FuncRef>,
    map_remove_tmp: Option<FuncRef>,
    map_eq: Option<FuncRef>,
    text_clone: Option<FuncRef>,
    text_len: Option<FuncRef>,
    text_eq: Option<FuncRef>,
    text_append_word: Option<FuncRef>,
    text_concat: Option<FuncRef>,
    text_slice: Option<FuncRef>,
    text_splice: Option<FuncRef>,
    text_truncate: Option<FuncRef>,
    text_query: Option<FuncRef>,
    heap_pack: Option<FuncRef>,
    cons_pack: Option<FuncRef>,
    heap_rewind: Option<FuncRef>,
    binary_mark: Option<FuncRef>,
    vec_map_mark: Option<FuncRef>,
    binary_rewind: Option<FuncRef>,
    text_mark: Option<FuncRef>,
    text_rewind: Option<FuncRef>,
    loop_arena_rewind: Option<FuncRef>,
    host_heap: Option<FuncRef>,
    host_call: Option<FuncRef>,
    pdict_get_bytes: Option<FuncRef>,
    pdict_put_bytes: Option<FuncRef>,
    pdict_erase_bytes: Option<FuncRef>,
    table_get_bytes: Option<FuncRef>,
    table_put_bytes: Option<FuncRef>,
    table_remove_bytes: Option<FuncRef>,
    ordered_first_bytes: Option<FuncRef>,
    ordered_next_bytes: Option<FuncRef>,
    ordered_walk_u64_bytes: Option<FuncRef>,
    atomic_u64: Option<FuncRef>,
    ets_insert_u64_4: Option<FuncRef>,
    ets_lookup_element_u64: Option<FuncRef>,
    ets_update_counter_u64: Option<FuncRef>,
    ets_update_element_u64: Option<FuncRef>,
    ets_member_u64: Option<FuncRef>,
    ets_delete_u64: Option<FuncRef>,
    pterm_get_bytes: Option<FuncRef>,
    pterm_get_len_bytes: Option<FuncRef>,
    pterm_get_u64_bytes: Option<FuncRef>,
    term_box_fast: Option<FuncRef>,
    term_unbox_fast: Option<FuncRef>,
    pterm_put_bytes: Option<FuncRef>,
    pterm_erase_bytes: Option<FuncRef>,
    atomic_array_u64: Option<FuncRef>,
    pdict_get_u64_bytes: Option<FuncRef>,
    pdict_get_k8_u64: Option<FuncRef>,
    pdict_put_k8_v8_discard: Option<FuncRef>,
    pdict_erase_k8_discard: Option<FuncRef>,
    table_get_u64_bytes: Option<FuncRef>,
    cache_get_bytes: Option<FuncRef>,
    cache_get_u64_bytes: Option<FuncRef>,
    cache_put_bytes: Option<FuncRef>,
    cache_key_op_bytes: Option<FuncRef>,
    bag_kv_bytes: Option<FuncRef>,
    zset_score_bytes: Option<FuncRef>,
    zset_member_bytes: Option<FuncRef>,
    table_get_len_bytes: Option<FuncRef>,
    heap_unpack: Option<FuncRef>,
    deep_clone: Option<FuncRef>,
    codec: Option<FuncRef>,
    value_codec: Option<FuncRef>,
    vec_ensure_owned_inplace: Option<FuncRef>,
    loop_arena_mark8: Option<FuncRef>,
    loop_arena_rewind8: Option<FuncRef>,
    exc_raise: Option<FuncRef>,
    classify_fault: Option<FuncRef>,
    exc_saved_trace: Option<FuncRef>,
    exc_trace: Option<FuncRef>,
    exc_restore_saved: Option<FuncRef>,
}

#[allow(dead_code)]
impl<'a> RuntimeHelperRefs<'a> {
    pub(super) fn new(module: &'a mut JITModule, ids: &'a mut RuntimeHelperIds, func: &mut cranelift_codegen::ir::Function, fuel: Counter) -> Self {
        let sp_id = ids.id_safepoint(module);
        let safepoint = MeteredImport::new(module.declare_func_in_func(sp_id, func), fuel);
        Self {
            module, ids, fuel, safepoint,
            frem_f32: None,
            frem_f64: None,
            print: None,
            wide_op: None,
            binary_new: None,
            binary_clone: None,
            binary_push: None,
            binary_push_wide: None,
            binary_push_float: None,
            binary_push_pair: None,
            binary_from_u64: None,
            binary_from_u64_concat: None,
            binary_push_u64: None,
            dispatch_lookup: None,
            dispatch_lookup_params: None,
            binary_concat: None,
            binary_eq: None,
            binary_slice: None,
            binary_slice_u64_moved: None,
            binary_pack_u64: None,
            binary_from_const: None,
            binary_concat_const: None,
            binary_pack_u64_concat_const: None,
            fill_ephemeral_blob: None,
            binary_pack_u64_scratch: None,
            vec_new: None,
            vec_new_splat: None,
            vec_clone: None,
            vec_len: None,
            vec_cap: None,
            vec_push1: None,
            vec_push2: None,
            vec_push_tmp: None,
            vec_push_tmp_len: None,
            vec_set1: None,
            vec_set_tmp: None,
            vec_insert1: None,
            vec_insert_tmp: None,
            vec_eq: None,
            json_eq: None,
            vec_slice: None,
            slice_from_vec: None,
            slice_eq: None,
            vec_from: None,
            vec_from_slice: None,
            vec_from_inline_tmp: None,
            vec_clear: None,
            vec_reserve: None,
            vec_extend: None,
            vec_extend_slice: None,
            vec_truncate: None,
            vec_reverse: None,
            vec_swap: None,
            vec_pop: None,
            vec_remove: None,
            map_string_key: None,
            map_key_to_text: None,
            map_new: None,
            map_clone: None,
            map_len: None,
            map_at: None,
            map_put1: None,
            map_get1: None,
            map_get_text1: None,
            map_get_text_tmp: None,
            map_get_concat_text1: None,
            map_get_concat_text_tmp: None,
            map_remove1: None,
            map_remove_text1: None,
            map_remove_text_tmp: None,
            map_put_1x2: None,
            map_put_tmp: None,
            map_get_tmp: None,
            map_remove_tmp: None,
            map_eq: None,
            text_clone: None,
            text_len: None,
            text_eq: None,
            text_append_word: None,
            text_concat: None,
            text_slice: None,
            text_splice: None,
            text_truncate: None,
            text_query: None,
            heap_pack: None,
            cons_pack: None,
            heap_rewind: None,
            binary_mark: None,
            vec_map_mark: None,
            binary_rewind: None,
            text_mark: None,
            text_rewind: None,
            loop_arena_rewind: None,
            host_heap: None,
            host_call: None,
            pdict_get_bytes: None,
            pdict_put_bytes: None,
            pdict_erase_bytes: None,
            table_get_bytes: None,
            table_put_bytes: None,
            table_remove_bytes: None,
            ordered_first_bytes: None,
            ordered_next_bytes: None,
            ordered_walk_u64_bytes: None,
            atomic_u64: None,
            ets_insert_u64_4: None,
            ets_lookup_element_u64: None,
            ets_update_counter_u64: None,
            ets_update_element_u64: None,
            ets_member_u64: None,
            ets_delete_u64: None,
            pterm_get_bytes: None,
            pterm_get_len_bytes: None,
            pterm_get_u64_bytes: None,
            term_box_fast: None,
            term_unbox_fast: None,
            pterm_put_bytes: None,
            pterm_erase_bytes: None,
            atomic_array_u64: None,
            pdict_get_u64_bytes: None,
            pdict_get_k8_u64: None,
            pdict_put_k8_v8_discard: None,
            pdict_erase_k8_discard: None,
            table_get_u64_bytes: None,
            cache_get_bytes: None,
            cache_get_u64_bytes: None,
            cache_put_bytes: None,
            cache_key_op_bytes: None,
            bag_kv_bytes: None,
            zset_score_bytes: None,
            zset_member_bytes: None,
            table_get_len_bytes: None,
            heap_unpack: None,
            deep_clone: None,
            codec: None,
            value_codec: None,
            vec_ensure_owned_inplace: None,
            loop_arena_mark8: None,
            loop_arena_rewind8: None,
            exc_raise: None,
            classify_fault: None,
            exc_saved_trace: None,
            exc_trace: None,
            exc_restore_saved: None,
        }
    }
    #[inline] pub(super) fn call_exc_raise(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = if let Some(r) = self.exc_raise { r } else {
            let id = self.ids.id_exc_raise(self.module);
            let r = self.module.declare_func_in_func(id, builder.func);
            self.exc_raise = Some(r);
            r
        };
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn call_classify_fault(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = if let Some(r) = self.classify_fault { r } else {
            let id = self.ids.id_classify_fault(self.module);
            let r = self.module.declare_func_in_func(id, builder.func);
            self.classify_fault = Some(r);
            r
        };
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn call_exc_saved_trace(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = if let Some(r) = self.exc_saved_trace { r } else {
            let id = self.ids.id_exc_saved_trace(self.module);
            let r = self.module.declare_func_in_func(id, builder.func);
            self.exc_saved_trace = Some(r);
            r
        };
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn call_exc_trace(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = if let Some(r) = self.exc_trace { r } else {
            let id = self.ids.id_exc_trace(self.module);
            let r = self.module.declare_func_in_func(id, builder.func);
            self.exc_trace = Some(r);
            r
        };
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn call_exc_restore_saved(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = if let Some(r) = self.exc_restore_saved { r } else {
            let id = self.ids.id_exc_restore_saved(self.module);
            let r = self.module.declare_func_in_func(id, builder.func);
            self.exc_restore_saved = Some(r);
            r
        };
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn frem_f32(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.frem_f32 { return r; }
        let id = self.ids.id_frem_f32(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.frem_f32 = Some(r);
        r
    }
    #[inline] pub(super) fn call_frem_f32(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.frem_f32(builder.func);
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn frem_f64(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.frem_f64 { return r; }
        let id = self.ids.id_frem_f64(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.frem_f64 = Some(r);
        r
    }
    #[inline] pub(super) fn call_frem_f64(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.frem_f64(builder.func);
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn print(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.print { return r; }
        let id = self.ids.id_print(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.print = Some(r);
        r
    }
    #[inline] pub(super) fn call_print(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.print(builder.func);
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn wide_op(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.wide_op { return r; }
        let id = self.ids.id_wide_op(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.wide_op = Some(r);
        r
    }
    #[inline] pub(super) fn call_wide_op(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.wide_op(builder.func);
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn binary_new(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.binary_new { return r; }
        let id = self.ids.id_binary_new(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.binary_new = Some(r);
        r
    }
    #[inline] pub(super) fn call_binary_new(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.binary_new(builder.func);
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn binary_clone(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.binary_clone { return r; }
        let id = self.ids.id_binary_clone(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.binary_clone = Some(r);
        r
    }
    #[inline] pub(super) fn call_binary_clone(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.binary_clone(builder.func);
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn binary_push(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.binary_push { return r; }
        let id = self.ids.id_binary_push(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.binary_push = Some(r);
        r
    }
    #[inline] pub(super) fn call_binary_push(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.binary_push(builder.func);
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn binary_push_wide(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.binary_push_wide { return r; }
        let id = self.ids.id_binary_push_wide(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.binary_push_wide = Some(r);
        r
    }
    #[inline] pub(super) fn call_binary_push_wide(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.binary_push_wide(builder.func);
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn binary_push_float(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.binary_push_float { return r; }
        let id = self.ids.id_binary_push_float(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.binary_push_float = Some(r);
        r
    }
    #[inline] pub(super) fn call_binary_push_float(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.binary_push_float(builder.func);
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn binary_push_pair(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.binary_push_pair { return r; }
        let id = self.ids.id_binary_push_pair(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.binary_push_pair = Some(r);
        r
    }
    #[inline] pub(super) fn call_binary_push_pair(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.binary_push_pair(builder.func);
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn binary_from_u64(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.binary_from_u64 { return r; }
        let id = self.ids.id_binary_from_u64(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.binary_from_u64 = Some(r);
        r
    }
    #[inline] pub(super) fn call_binary_from_u64(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.binary_from_u64(builder.func);
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn binary_from_u64_concat(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.binary_from_u64_concat { return r; }
        let id = self.ids.id_binary_from_u64_concat(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.binary_from_u64_concat = Some(r);
        r
    }
    #[inline] pub(super) fn call_binary_from_u64_concat(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.binary_from_u64_concat(builder.func);
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn binary_push_u64(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.binary_push_u64 { return r; }
        let id = self.ids.id_binary_push_u64(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.binary_push_u64 = Some(r);
        r
    }
    #[inline] pub(super) fn call_binary_push_u64(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.binary_push_u64(builder.func);
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn dispatch_lookup(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.dispatch_lookup { return r; }
        let id = self.ids.id_dispatch_lookup(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.dispatch_lookup = Some(r);
        r
    }
    #[inline] pub(super) fn call_dispatch_lookup(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.dispatch_lookup(builder.func);
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn dispatch_lookup_params(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.dispatch_lookup_params { return r; }
        let id = self.ids.id_dispatch_lookup_params(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.dispatch_lookup_params = Some(r);
        r
    }
    #[inline] pub(super) fn call_dispatch_lookup_params(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.dispatch_lookup_params(builder.func);
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn binary_concat(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.binary_concat { return r; }
        let id = self.ids.id_binary_concat(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.binary_concat = Some(r);
        r
    }
    #[inline] pub(super) fn call_binary_concat(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.binary_concat(builder.func);
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn binary_eq(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.binary_eq { return r; }
        let id = self.ids.id_binary_eq(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.binary_eq = Some(r);
        r
    }
    #[inline] pub(super) fn call_binary_eq(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.binary_eq(builder.func);
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn binary_slice(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.binary_slice { return r; }
        let id = self.ids.id_binary_slice(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.binary_slice = Some(r);
        r
    }
    #[inline] pub(super) fn call_binary_slice(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.binary_slice(builder.func);
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn binary_slice_u64_moved(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.binary_slice_u64_moved { return r; }
        let id = self.ids.id_binary_slice_u64_moved(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.binary_slice_u64_moved = Some(r);
        r
    }
    #[inline] pub(super) fn call_binary_slice_u64_moved(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.binary_slice_u64_moved(builder.func);
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn binary_pack_u64(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.binary_pack_u64 { return r; }
        let id = self.ids.id_binary_pack_u64(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.binary_pack_u64 = Some(r);
        r
    }
    #[inline] pub(super) fn call_binary_pack_u64(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.binary_pack_u64(builder.func);
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn binary_from_const(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.binary_from_const { return r; }
        let id = self.ids.id_binary_from_const(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.binary_from_const = Some(r);
        r
    }
    #[inline] pub(super) fn call_binary_from_const(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.binary_from_const(builder.func);
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn binary_concat_const(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.binary_concat_const { return r; }
        let id = self.ids.id_binary_concat_const(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.binary_concat_const = Some(r);
        r
    }
    #[inline] pub(super) fn call_binary_concat_const(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.binary_concat_const(builder.func);
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn binary_pack_u64_concat_const(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.binary_pack_u64_concat_const { return r; }
        let id = self.ids.id_binary_pack_u64_concat_const(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.binary_pack_u64_concat_const = Some(r);
        r
    }
    #[inline] pub(super) fn call_binary_pack_u64_concat_const(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.binary_pack_u64_concat_const(builder.func);
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn fill_ephemeral_blob(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.fill_ephemeral_blob { return r; }
        let id = self.ids.id_fill_ephemeral_blob(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.fill_ephemeral_blob = Some(r);
        r
    }
    #[inline] pub(super) fn call_fill_ephemeral_blob(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.fill_ephemeral_blob(builder.func);
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn binary_pack_u64_scratch(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.binary_pack_u64_scratch { return r; }
        let id = self.ids.id_binary_pack_u64_scratch(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.binary_pack_u64_scratch = Some(r);
        r
    }
    #[inline] pub(super) fn call_binary_pack_u64_scratch(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.binary_pack_u64_scratch(builder.func);
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn vec_new(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.vec_new { return r; }
        let id = self.ids.id_vec_new(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.vec_new = Some(r);
        r
    }
    #[inline] pub(super) fn call_vec_new(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.vec_new(builder.func);
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn vec_new_splat(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.vec_new_splat { return r; }
        let id = self.ids.id_vec_new_splat(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.vec_new_splat = Some(r);
        r
    }
    #[inline] pub(super) fn call_vec_new_splat(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.vec_new_splat(builder.func);
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn vec_clone(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.vec_clone { return r; }
        let id = self.ids.id_vec_clone(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.vec_clone = Some(r);
        r
    }
    #[inline] pub(super) fn call_vec_clone(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.vec_clone(builder.func);
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn vec_len(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.vec_len { return r; }
        let id = self.ids.id_vec_len(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.vec_len = Some(r);
        r
    }
    #[inline] pub(super) fn call_vec_len(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.vec_len(builder.func);
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn vec_cap(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.vec_cap { return r; }
        let id = self.ids.id_vec_cap(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.vec_cap = Some(r);
        r
    }
    #[inline] pub(super) fn call_vec_cap(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.vec_cap(builder.func);
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn vec_push1(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.vec_push1 { return r; }
        let id = self.ids.id_vec_push1(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.vec_push1 = Some(r);
        r
    }
    #[inline] pub(super) fn call_vec_push1(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.vec_push1(builder.func);
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn vec_push2(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.vec_push2 { return r; }
        let id = self.ids.id_vec_push2(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.vec_push2 = Some(r);
        r
    }
    #[inline] pub(super) fn call_vec_push2(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.vec_push2(builder.func);
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn vec_push_tmp(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.vec_push_tmp { return r; }
        let id = self.ids.id_vec_push_tmp(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.vec_push_tmp = Some(r);
        r
    }
    #[inline] pub(super) fn call_vec_push_tmp(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.vec_push_tmp(builder.func);
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn vec_push_tmp_len(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.vec_push_tmp_len { return r; }
        let id = self.ids.id_vec_push_tmp_len(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.vec_push_tmp_len = Some(r);
        r
    }
    #[inline] pub(super) fn call_vec_push_tmp_len(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.vec_push_tmp_len(builder.func);
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn vec_set1(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.vec_set1 { return r; }
        let id = self.ids.id_vec_set1(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.vec_set1 = Some(r);
        r
    }
    #[inline] pub(super) fn call_vec_set1(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.vec_set1(builder.func);
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn vec_set_tmp(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.vec_set_tmp { return r; }
        let id = self.ids.id_vec_set_tmp(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.vec_set_tmp = Some(r);
        r
    }
    #[inline] pub(super) fn call_vec_set_tmp(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.vec_set_tmp(builder.func);
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn vec_insert1(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.vec_insert1 { return r; }
        let id = self.ids.id_vec_insert1(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.vec_insert1 = Some(r);
        r
    }
    #[inline] pub(super) fn call_vec_insert1(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.vec_insert1(builder.func);
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn vec_insert_tmp(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.vec_insert_tmp { return r; }
        let id = self.ids.id_vec_insert_tmp(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.vec_insert_tmp = Some(r);
        r
    }
    #[inline] pub(super) fn call_vec_insert_tmp(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.vec_insert_tmp(builder.func);
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn vec_eq(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.vec_eq { return r; }
        let id = self.ids.id_vec_eq(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.vec_eq = Some(r);
        r
    }
    #[inline] pub(super) fn call_vec_eq(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.vec_eq(builder.func);
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn json_eq(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.json_eq { return r; }
        let id = self.ids.id_json_eq(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.json_eq = Some(r);
        r
    }
    #[inline] pub(super) fn call_json_eq(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.json_eq(builder.func);
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn vec_slice(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.vec_slice { return r; }
        let id = self.ids.id_vec_slice(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.vec_slice = Some(r);
        r
    }
    #[inline] pub(super) fn call_vec_slice(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.vec_slice(builder.func);
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn slice_from_vec(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.slice_from_vec { return r; }
        let id = self.ids.id_slice_from_vec(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.slice_from_vec = Some(r);
        r
    }
    #[inline] pub(super) fn call_slice_from_vec(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.slice_from_vec(builder.func);
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn slice_eq(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.slice_eq { return r; }
        let id = self.ids.id_slice_eq(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.slice_eq = Some(r);
        r
    }
    #[inline] pub(super) fn call_slice_eq(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.slice_eq(builder.func);
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn vec_from(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.vec_from { return r; }
        let id = self.ids.id_vec_from(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.vec_from = Some(r);
        r
    }
    #[inline] pub(super) fn call_vec_from(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.vec_from(builder.func);
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn vec_from_slice(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.vec_from_slice { return r; }
        let id = self.ids.id_vec_from_slice(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.vec_from_slice = Some(r);
        r
    }
    #[inline] pub(super) fn call_vec_from_slice(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.vec_from_slice(builder.func);
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn vec_extend_slice(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.vec_extend_slice { return r; }
        let id = self.ids.id_vec_extend_slice(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.vec_extend_slice = Some(r);
        r
    }
    #[inline] pub(super) fn call_vec_extend_slice(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.vec_extend_slice(builder.func);
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn vec_from_inline_tmp(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.vec_from_inline_tmp { return r; }
        let id = self.ids.id_vec_from_inline_tmp(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.vec_from_inline_tmp = Some(r);
        r
    }
    #[inline] pub(super) fn call_vec_from_inline_tmp(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.vec_from_inline_tmp(builder.func);
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn vec_clear(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.vec_clear { return r; }
        let id = self.ids.id_vec_clear(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.vec_clear = Some(r);
        r
    }
    #[inline] pub(super) fn call_vec_clear(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.vec_clear(builder.func);
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn vec_reserve(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.vec_reserve { return r; }
        let id = self.ids.id_vec_reserve(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.vec_reserve = Some(r);
        r
    }
    #[inline] pub(super) fn call_vec_reserve(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.vec_reserve(builder.func);
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn vec_extend(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.vec_extend { return r; }
        let id = self.ids.id_vec_extend(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.vec_extend = Some(r);
        r
    }
    #[inline] pub(super) fn call_vec_extend(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.vec_extend(builder.func);
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn vec_truncate(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.vec_truncate { return r; }
        let id = self.ids.id_vec_truncate(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.vec_truncate = Some(r);
        r
    }
    #[inline] pub(super) fn call_vec_truncate(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.vec_truncate(builder.func);
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn vec_reverse(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.vec_reverse { return r; }
        let id = self.ids.id_vec_reverse(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.vec_reverse = Some(r);
        r
    }
    #[inline] pub(super) fn call_vec_reverse(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.vec_reverse(builder.func);
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn vec_swap(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.vec_swap { return r; }
        let id = self.ids.id_vec_swap(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.vec_swap = Some(r);
        r
    }
    #[inline] pub(super) fn call_vec_swap(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.vec_swap(builder.func);
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn vec_pop(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.vec_pop { return r; }
        let id = self.ids.id_vec_pop(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.vec_pop = Some(r);
        r
    }
    #[inline] pub(super) fn call_vec_pop(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.vec_pop(builder.func);
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn vec_remove(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.vec_remove { return r; }
        let id = self.ids.id_vec_remove(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.vec_remove = Some(r);
        r
    }
    #[inline] pub(super) fn call_vec_remove(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.vec_remove(builder.func);
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn map_string_key(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.map_string_key { return r; }
        let id = self.ids.id_map_string_key(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.map_string_key = Some(r);
        r
    }
    #[inline] pub(super) fn call_map_string_key(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.map_string_key(builder.func);
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn map_key_to_text(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.map_key_to_text { return r; }
        let id = self.ids.id_map_key_to_text(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.map_key_to_text = Some(r);
        r
    }
    #[inline] pub(super) fn call_map_key_to_text(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.map_key_to_text(builder.func);
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn map_new(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.map_new { return r; }
        let id = self.ids.id_map_new(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.map_new = Some(r);
        r
    }
    #[inline] pub(super) fn call_map_new(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.map_new(builder.func);
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn map_clone(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.map_clone { return r; }
        let id = self.ids.id_map_clone(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.map_clone = Some(r);
        r
    }
    #[inline] pub(super) fn call_map_clone(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.map_clone(builder.func);
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn map_len(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.map_len { return r; }
        let id = self.ids.id_map_len(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.map_len = Some(r);
        r
    }
    #[inline] pub(super) fn call_map_len(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.map_len(builder.func);
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn map_at(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.map_at { return r; }
        let id = self.ids.id_map_at(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.map_at = Some(r);
        r
    }
    #[inline] pub(super) fn call_map_at(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.map_at(builder.func);
        MeteredImport::new(fref, self.fuel).call(builder, args)
    }
    #[inline] pub(super) fn map_put1(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.map_put1 { return r; }
        let id = self.ids.id_map_put1(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.map_put1 = Some(r);
        r
    }
    #[inline] pub(super) fn call_map_put1(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.map_put1(builder.func);
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn map_get1(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.map_get1 { return r; }
        let id = self.ids.id_map_get1(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.map_get1 = Some(r);
        r
    }
    #[inline] pub(super) fn call_map_get1(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.map_get1(builder.func);
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn map_get_text1(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.map_get_text1 { return r; }
        let id = self.ids.id_map_get_text1(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.map_get_text1 = Some(r);
        r
    }
    #[inline] pub(super) fn call_map_get_text1(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.map_get_text1(builder.func);
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn map_get_text_tmp(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.map_get_text_tmp { return r; }
        let id = self.ids.id_map_get_text_tmp(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.map_get_text_tmp = Some(r);
        r
    }
    #[inline] pub(super) fn call_map_get_text_tmp(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.map_get_text_tmp(builder.func);
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn map_get_concat_text1(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.map_get_concat_text1 { return r; }
        let id = self.ids.id_map_get_concat_text1(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.map_get_concat_text1 = Some(r);
        r
    }
    #[inline] pub(super) fn call_map_get_concat_text1(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.map_get_concat_text1(builder.func);
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn map_get_concat_text_tmp(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.map_get_concat_text_tmp { return r; }
        let id = self.ids.id_map_get_concat_text_tmp(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.map_get_concat_text_tmp = Some(r);
        r
    }
    #[inline] pub(super) fn call_map_get_concat_text_tmp(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.map_get_concat_text_tmp(builder.func);
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn map_remove1(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.map_remove1 { return r; }
        let id = self.ids.id_map_remove1(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.map_remove1 = Some(r);
        r
    }
    #[inline] pub(super) fn call_map_remove1(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.map_remove1(builder.func);
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn map_remove_text1(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.map_remove_text1 { return r; }
        let id = self.ids.id_map_remove_text1(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.map_remove_text1 = Some(r);
        r
    }
    #[inline] pub(super) fn call_map_remove_text1(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.map_remove_text1(builder.func);
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn map_remove_text_tmp(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.map_remove_text_tmp { return r; }
        let id = self.ids.id_map_remove_text_tmp(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.map_remove_text_tmp = Some(r);
        r
    }
    #[inline] pub(super) fn call_map_remove_text_tmp(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.map_remove_text_tmp(builder.func);
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn map_put_1x2(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.map_put_1x2 { return r; }
        let id = self.ids.id_map_put_1x2(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.map_put_1x2 = Some(r);
        r
    }
    #[inline] pub(super) fn call_map_put_1x2(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.map_put_1x2(builder.func);
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn map_put_tmp(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.map_put_tmp { return r; }
        let id = self.ids.id_map_put_tmp(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.map_put_tmp = Some(r);
        r
    }
    #[inline] pub(super) fn call_map_put_tmp(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.map_put_tmp(builder.func);
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn map_get_tmp(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.map_get_tmp { return r; }
        let id = self.ids.id_map_get_tmp(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.map_get_tmp = Some(r);
        r
    }
    #[inline] pub(super) fn call_map_get_tmp(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.map_get_tmp(builder.func);
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn map_remove_tmp(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.map_remove_tmp { return r; }
        let id = self.ids.id_map_remove_tmp(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.map_remove_tmp = Some(r);
        r
    }
    #[inline] pub(super) fn call_map_remove_tmp(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.map_remove_tmp(builder.func);
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn map_eq(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.map_eq { return r; }
        let id = self.ids.id_map_eq(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.map_eq = Some(r);
        r
    }
    #[inline] pub(super) fn call_map_eq(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.map_eq(builder.func);
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn text_clone(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.text_clone { return r; }
        let id = self.ids.id_text_clone(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.text_clone = Some(r);
        r
    }
    #[inline] pub(super) fn call_text_clone(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.text_clone(builder.func);
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn text_len(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.text_len { return r; }
        let id = self.ids.id_text_len(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.text_len = Some(r);
        r
    }
    #[inline] pub(super) fn call_text_len(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.text_len(builder.func);
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn text_eq(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.text_eq { return r; }
        let id = self.ids.id_text_eq(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.text_eq = Some(r);
        r
    }
    #[inline] pub(super) fn call_text_eq(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.text_eq(builder.func);
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn text_append_word(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.text_append_word { return r; }
        let id = self.ids.id_text_append_word(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.text_append_word = Some(r);
        r
    }
    #[inline] pub(super) fn call_text_append_word(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.text_append_word(builder.func);
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn text_concat(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.text_concat { return r; }
        let id = self.ids.id_text_concat(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.text_concat = Some(r);
        r
    }
    #[inline] pub(super) fn call_text_concat(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.text_concat(builder.func);
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn text_slice(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.text_slice { return r; }
        let id = self.ids.id_text_slice(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.text_slice = Some(r);
        r
    }
    #[inline] pub(super) fn call_text_slice(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.text_slice(builder.func);
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn text_splice(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.text_splice { return r; }
        let id = self.ids.id_text_splice(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.text_splice = Some(r);
        r
    }
    #[inline] pub(super) fn call_text_splice(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.text_splice(builder.func);
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn text_truncate(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.text_truncate { return r; }
        let id = self.ids.id_text_truncate(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.text_truncate = Some(r);
        r
    }
    #[inline] pub(super) fn call_text_truncate(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.text_truncate(builder.func);
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn text_query(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.text_query { return r; }
        let id = self.ids.id_text_query(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.text_query = Some(r);
        r
    }
    #[inline] pub(super) fn call_text_query(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.text_query(builder.func);
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn heap_pack(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.heap_pack { return r; }
        let id = self.ids.id_heap_pack(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.heap_pack = Some(r);
        r
    }
    #[inline] pub(super) fn call_heap_pack(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.heap_pack(builder.func);
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn cons_pack(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.cons_pack { return r; }
        let id = self.ids.id_cons_pack(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.cons_pack = Some(r);
        r
    }
    #[inline] pub(super) fn call_cons_pack(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.cons_pack(builder.func);
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn heap_rewind(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.heap_rewind { return r; }
        let id = self.ids.id_heap_rewind(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.heap_rewind = Some(r);
        r
    }
    #[inline] pub(super) fn call_heap_rewind(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.heap_rewind(builder.func);
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn binary_mark(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.binary_mark { return r; }
        let id = self.ids.id_binary_mark(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.binary_mark = Some(r);
        r
    }
    #[inline] pub(super) fn call_binary_mark(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.binary_mark(builder.func);
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn vec_map_mark(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.vec_map_mark { return r; }
        let id = self.ids.id_vec_map_mark(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.vec_map_mark = Some(r);
        r
    }
    #[inline] pub(super) fn call_vec_map_mark(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.vec_map_mark(builder.func);
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn binary_rewind(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.binary_rewind { return r; }
        let id = self.ids.id_binary_rewind(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.binary_rewind = Some(r);
        r
    }
    #[inline] pub(super) fn call_binary_rewind(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.binary_rewind(builder.func);
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn text_mark(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.text_mark { return r; }
        let id = self.ids.id_text_mark(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.text_mark = Some(r);
        r
    }
    #[inline] pub(super) fn call_text_mark(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.text_mark(builder.func);
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn text_rewind(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.text_rewind { return r; }
        let id = self.ids.id_text_rewind(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.text_rewind = Some(r);
        r
    }
    #[inline] pub(super) fn call_text_rewind(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.text_rewind(builder.func);
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn loop_arena_rewind(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.loop_arena_rewind { return r; }
        let id = self.ids.id_loop_arena_rewind(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.loop_arena_rewind = Some(r);
        r
    }
    #[inline] pub(super) fn call_loop_arena_rewind(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.loop_arena_rewind(builder.func);
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn call_vec_ensure_owned_inplace(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let r = match self.vec_ensure_owned_inplace {
            Some(r) => r,
            None => {
                let id = self.ids.id_vec_ensure_owned_inplace(self.module);
                let r = self.module.declare_func_in_func(id, builder.func);
                self.vec_ensure_owned_inplace = Some(r);
                r
            }
        };
        builder.ins().call(r, args)
    }
    #[inline] pub(super) fn call_loop_arena_mark8(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let r = match self.loop_arena_mark8 {
            Some(r) => r,
            None => {
                let id = self.ids.id_loop_arena_mark8(self.module);
                let r = self.module.declare_func_in_func(id, builder.func);
                self.loop_arena_mark8 = Some(r);
                r
            }
        };
        builder.ins().call(r, args)
    }
    #[inline] pub(super) fn call_loop_arena_rewind8(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let r = match self.loop_arena_rewind8 {
            Some(r) => r,
            None => {
                let id = self.ids.id_loop_arena_rewind8(self.module);
                let r = self.module.declare_func_in_func(id, builder.func);
                self.loop_arena_rewind8 = Some(r);
                r
            }
        };
        builder.ins().call(r, args)
    }
    #[inline] pub(super) fn host_heap(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.host_heap { return r; }
        let id = self.ids.id_host_heap(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.host_heap = Some(r);
        r
    }
    #[inline] pub(super) fn call_host_heap(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.host_heap(builder.func);
        MeteredImport::new(fref, self.fuel).call(builder, args)
    }
    #[inline] pub(super) fn host_call(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.host_call { return r; }
        let id = self.ids.id_host_call(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.host_call = Some(r);
        r
    }
    #[inline] pub(super) fn call_host_call(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.host_call(builder.func);
        MeteredImport::new(fref, self.fuel).call(builder, args)
    }
    #[inline] pub(super) fn pdict_get_bytes(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.pdict_get_bytes { return r; }
        let id = self.ids.id_pdict_get_bytes(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.pdict_get_bytes = Some(r);
        r
    }
    #[inline] pub(super) fn call_pdict_get_bytes(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.pdict_get_bytes(builder.func);
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn pdict_put_bytes(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.pdict_put_bytes { return r; }
        let id = self.ids.id_pdict_put_bytes(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.pdict_put_bytes = Some(r);
        r
    }
    #[inline] pub(super) fn call_pdict_put_bytes(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.pdict_put_bytes(builder.func);
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn pdict_erase_bytes(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.pdict_erase_bytes { return r; }
        let id = self.ids.id_pdict_erase_bytes(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.pdict_erase_bytes = Some(r);
        r
    }
    #[inline] pub(super) fn call_pdict_erase_bytes(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.pdict_erase_bytes(builder.func);
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn table_get_len_bytes(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.table_get_len_bytes { return r; }
        let id = self.ids.id_table_get_len_bytes(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.table_get_len_bytes = Some(r);
        r
    }
    #[inline] pub(super) fn call_table_get_len_bytes(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.table_get_len_bytes(builder.func);
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn table_get_bytes(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.table_get_bytes { return r; }
        let id = self.ids.id_table_get_bytes(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.table_get_bytes = Some(r);
        r
    }
    #[inline] pub(super) fn call_table_get_bytes(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.table_get_bytes(builder.func);
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn table_put_bytes(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.table_put_bytes { return r; }
        let id = self.ids.id_table_put_bytes(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.table_put_bytes = Some(r);
        r
    }
    #[inline] pub(super) fn call_table_put_bytes(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.table_put_bytes(builder.func);
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn table_remove_bytes(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.table_remove_bytes { return r; }
        let id = self.ids.id_table_remove_bytes(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.table_remove_bytes = Some(r);
        r
    }
    #[inline] pub(super) fn call_table_remove_bytes(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.table_remove_bytes(builder.func);
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn ordered_first_bytes(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.ordered_first_bytes { return r; }
        let id = self.ids.id_ordered_first_bytes(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.ordered_first_bytes = Some(r);
        r
    }
    #[inline] pub(super) fn call_ordered_first_bytes(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.ordered_first_bytes(builder.func);
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn ordered_next_bytes(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.ordered_next_bytes { return r; }
        let id = self.ids.id_ordered_next_bytes(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.ordered_next_bytes = Some(r);
        r
    }
    #[inline] pub(super) fn call_ordered_next_bytes(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.ordered_next_bytes(builder.func);
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn ordered_walk_u64_bytes(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.ordered_walk_u64_bytes { return r; }
        let id = self.ids.id_ordered_walk_u64_bytes(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.ordered_walk_u64_bytes = Some(r);
        r
    }
    #[inline] pub(super) fn call_ordered_walk_u64_bytes(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.ordered_walk_u64_bytes(builder.func);
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn atomic_u64(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.atomic_u64 { return r; }
        let id = self.ids.id_atomic_u64(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.atomic_u64 = Some(r);
        r
    }
    #[inline] pub(super) fn call_atomic_u64(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.atomic_u64(builder.func);
        builder.ins().call(fref, args)
    }

    #[inline] pub(super) fn call_ets_insert_u64_4(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = if let Some(r) = self.ets_insert_u64_4 { r } else {
            let id = self.ids.id_ets_insert_u64_4(self.module);
            let r = self.module.declare_func_in_func(id, builder.func);
            self.ets_insert_u64_4 = Some(r);
            r
        };
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn call_ets_lookup_element_u64(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = if let Some(r) = self.ets_lookup_element_u64 { r } else {
            let id = self.ids.id_ets_lookup_element_u64(self.module);
            let r = self.module.declare_func_in_func(id, builder.func);
            self.ets_lookup_element_u64 = Some(r);
            r
        };
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn call_ets_update_counter_u64(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = if let Some(r) = self.ets_update_counter_u64 { r } else {
            let id = self.ids.id_ets_update_counter_u64(self.module);
            let r = self.module.declare_func_in_func(id, builder.func);
            self.ets_update_counter_u64 = Some(r);
            r
        };
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn call_ets_update_element_u64(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = if let Some(r) = self.ets_update_element_u64 { r } else {
            let id = self.ids.id_ets_update_element_u64(self.module);
            let r = self.module.declare_func_in_func(id, builder.func);
            self.ets_update_element_u64 = Some(r);
            r
        };
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn call_ets_member_u64(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = if let Some(r) = self.ets_member_u64 { r } else {
            let id = self.ids.id_ets_member_u64(self.module);
            let r = self.module.declare_func_in_func(id, builder.func);
            self.ets_member_u64 = Some(r);
            r
        };
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn call_ets_delete_u64(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = if let Some(r) = self.ets_delete_u64 { r } else {
            let id = self.ids.id_ets_delete_u64(self.module);
            let r = self.module.declare_func_in_func(id, builder.func);
            self.ets_delete_u64 = Some(r);
            r
        };
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn call_pterm_get_bytes(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = if let Some(r) = self.pterm_get_bytes { r } else {
            let id = self.ids.id_pterm_get_bytes(self.module);
            let r = self.module.declare_func_in_func(id, builder.func);
            self.pterm_get_bytes = Some(r);
            r
        };
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn call_pterm_get_len_bytes(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = if let Some(r) = self.pterm_get_len_bytes { r } else {
            let id = self.ids.id_pterm_get_len_bytes(self.module);
            let r = self.module.declare_func_in_func(id, builder.func);
            self.pterm_get_len_bytes = Some(r);
            r
        };
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn call_term_box_fast(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = if let Some(r) = self.term_box_fast { r } else {
            let id = self.ids.id_term_box_fast(self.module);
            let r = self.module.declare_func_in_func(id, builder.func);
            self.term_box_fast = Some(r);
            r
        };
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn call_term_unbox_fast(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = if let Some(r) = self.term_unbox_fast { r } else {
            let id = self.ids.id_term_unbox_fast(self.module);
            let r = self.module.declare_func_in_func(id, builder.func);
            self.term_unbox_fast = Some(r);
            r
        };
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn call_pterm_get_u64_bytes(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = if let Some(r) = self.pterm_get_u64_bytes { r } else {
            let id = self.ids.id_pterm_get_u64_bytes(self.module);
            let r = self.module.declare_func_in_func(id, builder.func);
            self.pterm_get_u64_bytes = Some(r);
            r
        };
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn call_pterm_put_bytes(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = if let Some(r) = self.pterm_put_bytes { r } else {
            let id = self.ids.id_pterm_put_bytes(self.module);
            let r = self.module.declare_func_in_func(id, builder.func);
            self.pterm_put_bytes = Some(r);
            r
        };
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn call_pterm_erase_bytes(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = if let Some(r) = self.pterm_erase_bytes { r } else {
            let id = self.ids.id_pterm_erase_bytes(self.module);
            let r = self.module.declare_func_in_func(id, builder.func);
            self.pterm_erase_bytes = Some(r);
            r
        };
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn call_atomic_array_u64(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = if let Some(r) = self.atomic_array_u64 { r } else {
            let id = self.ids.id_atomic_array_u64(self.module);
            let r = self.module.declare_func_in_func(id, builder.func);
            self.atomic_array_u64 = Some(r);
            r
        };
        builder.ins().call(fref, args)
    }

    #[inline] pub(super) fn pdict_get_u64_bytes(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.pdict_get_u64_bytes { return r; }
        let id = self.ids.id_pdict_get_u64_bytes(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.pdict_get_u64_bytes = Some(r);
        r
    }
    #[inline] pub(super) fn call_pdict_get_u64_bytes(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.pdict_get_u64_bytes(builder.func);
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn pdict_get_k8_u64(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.pdict_get_k8_u64 { return r; }
        let id = self.ids.id_pdict_get_k8_u64(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.pdict_get_k8_u64 = Some(r);
        r
    }
    #[inline] pub(super) fn call_pdict_get_k8_u64(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.pdict_get_k8_u64(builder.func);
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn pdict_put_k8_v8_discard(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.pdict_put_k8_v8_discard { return r; }
        let id = self.ids.id_pdict_put_k8_v8_discard(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.pdict_put_k8_v8_discard = Some(r);
        r
    }
    #[inline] pub(super) fn call_pdict_put_k8_v8_discard(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.pdict_put_k8_v8_discard(builder.func);
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn pdict_erase_k8_discard(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.pdict_erase_k8_discard { return r; }
        let id = self.ids.id_pdict_erase_k8_discard(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.pdict_erase_k8_discard = Some(r);
        r
    }
    #[inline] pub(super) fn call_pdict_erase_k8_discard(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.pdict_erase_k8_discard(builder.func);
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn table_get_u64_bytes(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.table_get_u64_bytes { return r; }
        let id = self.ids.id_table_get_u64_bytes(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.table_get_u64_bytes = Some(r);
        r
    }
    #[inline] pub(super) fn call_table_get_u64_bytes(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.table_get_u64_bytes(builder.func);
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn cache_get_bytes(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.cache_get_bytes { return r; }
        let id = self.ids.id_cache_get_bytes(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.cache_get_bytes = Some(r);
        r
    }
    #[inline] pub(super) fn call_cache_get_bytes(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.cache_get_bytes(builder.func);
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn cache_get_u64_bytes(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.cache_get_u64_bytes { return r; }
        let id = self.ids.id_cache_get_u64_bytes(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.cache_get_u64_bytes = Some(r);
        r
    }
    #[inline] pub(super) fn call_cache_get_u64_bytes(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.cache_get_u64_bytes(builder.func);
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn cache_put_bytes(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.cache_put_bytes { return r; }
        let id = self.ids.id_cache_put_bytes(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.cache_put_bytes = Some(r);
        r
    }
    #[inline] pub(super) fn call_cache_put_bytes(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.cache_put_bytes(builder.func);
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn cache_key_op_bytes(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.cache_key_op_bytes { return r; }
        let id = self.ids.id_cache_key_op_bytes(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.cache_key_op_bytes = Some(r);
        r
    }
    #[inline] pub(super) fn call_cache_key_op_bytes(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.cache_key_op_bytes(builder.func);
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn bag_kv_bytes(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.bag_kv_bytes { return r; }
        let id = self.ids.id_bag_kv_bytes(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.bag_kv_bytes = Some(r);
        r
    }
    #[inline] pub(super) fn call_bag_kv_bytes(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.bag_kv_bytes(builder.func);
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn zset_score_bytes(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.zset_score_bytes { return r; }
        let id = self.ids.id_zset_score_bytes(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.zset_score_bytes = Some(r);
        r
    }
    #[inline] pub(super) fn call_zset_score_bytes(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.zset_score_bytes(builder.func);
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn zset_member_bytes(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.zset_member_bytes { return r; }
        let id = self.ids.id_zset_member_bytes(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.zset_member_bytes = Some(r);
        r
    }
    #[inline] pub(super) fn call_zset_member_bytes(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.zset_member_bytes(builder.func);
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn heap_unpack(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.heap_unpack { return r; }
        let id = self.ids.id_heap_unpack(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.heap_unpack = Some(r);
        r
    }
    #[inline] pub(super) fn call_heap_unpack(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.heap_unpack(builder.func);
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn deep_clone(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.deep_clone { return r; }
        let id = self.ids.id_deep_clone(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.deep_clone = Some(r);
        r
    }
    #[inline] pub(super) fn call_deep_clone(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.deep_clone(builder.func);
        builder.ins().call(fref, args)
    }
    #[inline] pub(super) fn codec(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.codec { return r; }
        let id = self.ids.id_codec(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.codec = Some(r);
        r
    }
    #[inline] pub(super) fn call_codec(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.codec(builder.func);
        MeteredImport::new(fref, self.fuel).call(builder, args)
    }
    #[inline] pub(super) fn value_codec(&mut self, func: &mut cranelift_codegen::ir::Function) -> FuncRef {
        if let Some(r) = self.value_codec { return r; }
        let id = self.ids.id_value_codec(self.module);
        let r = self.module.declare_func_in_func(id, func);
        self.value_codec = Some(r);
        r
    }
    #[inline] pub(super) fn call_value_codec(&mut self, builder: &mut FunctionBuilder, args: &[ClifVal]) -> cranelift_codegen::ir::Inst {
        let fref = self.value_codec(builder.func);
        MeteredImport::new(fref, self.fuel).call(builder, args)
    }
}

pub(super) fn slot_base(builder: &mut FunctionBuilder, ctx: ClifVal, field: i32) -> ClifVal {
    let ptr_ty = builder.func.dfg.value_type(ctx);
    builder.ins().load(ptr_ty, MemFlags::trusted(), ctx, field)
}

pub(super) fn load_slot(builder: &mut FunctionBuilder, ctx: ClifVal, field: i32, byte: i32) -> ClifVal {
    let base = slot_base(builder, ctx, field);
    builder.ins().load(types::I64, MemFlags::trusted(), base, byte)
}

pub(super) fn store_slot(builder: &mut FunctionBuilder, ctx: ClifVal, field: i32, byte: i32, value: ClifVal) {
    let base = slot_base(builder, ctx, field);
    builder.ins().store(MemFlags::trusted(), value, base, byte);
}

/// Materialize one aggregate with a single load of the scratch address.
/// No runtime call can replace the scratch view between these stores.
pub(super) fn store_slots(
    builder: &mut FunctionBuilder, ctx: ClifVal, field: i32, values: &[ClifVal], slot_types: &[types::Type],
) {
    debug_assert_eq!(values.len(), slot_types.len());
    let base = slot_base(builder, ctx, field);
    for (i, (&value, &ty)) in values.iter().zip(slot_types).enumerate() {
        let raw = pack_slot_to_i64(builder, value, ty);
        builder.ins().store(MemFlags::trusted(), raw, base, i as i32 * 8);
    }
}

// Keep the common scalar calling convention. Wider calls stage their
// flattened arguments in call-local scratch, read into SSA at callee entry.
const DIRECT_ARGUMENT_SLOTS: usize = 32;

fn direct_arguments(func: &Function) -> Result<bool, String> {
    Ok(super::slots::argument_width(func).ok_or("invalid parameter shape")? <= DIRECT_ARGUMENT_SLOTS)
}

// A call tree made only of scalar operations and calls to itself cannot grow
// the arena or reenter another guest tree. Previously visited depths therefore
// have exactly the same footprint for the lifetime of this invocation.
pub(super) fn scalar_self_recursion(func: &Function) -> bool {
    if func.blocks.iter().any(|b| b.fault_target.is_some()) {
        return false;
    }
    if !func.kinds.iter().all(|s| matches!(s, ValueShape::U64 | ValueShape::I64 | ValueShape::Bool)) {
        return false;
    }
    let mut recursive = false;
    for op in func.blocks.iter().flat_map(|b| &b.operations) {
        match op {
            Op::Call { name, .. } | Op::CallUnit { name, .. } if name == &func.name => recursive = true,
            Op::Const { .. } | Op::Binary { .. } | Op::Equal { .. } | Op::Unary { .. } | Op::Phi { .. } => {}
            _ => return false,
        }
    }
    recursive
}

pub(super) fn call_function(builder: &mut FunctionBuilder, fuel: Counter, ctx: ClifVal, depth: ClifVal, callee: FuncRef,
    args: &[Reg], regs: &[Vec<ClifVal>]) -> cranelift_codegen::ir::Inst {
    let values = args.iter().flat_map(|arg| regs[arg.0].iter().copied());
    if args.iter().map(|arg| regs[arg.0].len()).sum::<usize>() <= DIRECT_ARGUMENT_SLOTS {
        let mut direct = vec![ctx, depth];
        direct.extend(values);
        fuel.guest_call(builder, callee, &direct)
    } else {
        let base = slot_base(builder, ctx, OFF_ARG_SLOTS);
        for (i, value) in values.enumerate() {
            let ty = builder.func.dfg.value_type(value);
            let raw = pack_slot_to_i64(builder, value, ty);
            builder.ins().store(MemFlags::trusted(), raw, base, i as i32 * 8);
        }
        fuel.guest_call(builder, callee, &[ctx, depth])
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ReturnAbi {
    Scratch,
    Word,
    ByteAndWord,
}

impl ReturnAbi {
    fn of(func: &Function) -> Self {
        let Some(layout) = func.signature.result.as_ref().and_then(ShapeLayout::of) else {
            return Self::Scratch;
        };
        match layout.slots.as_slice() {
            [types::I64] => Self::Word,
            [types::I8, types::I64] => Self::ByteAndWord,
            _ => Self::Scratch,
        }
    }
}

// The internal two-register ABI shares the first register between the guest's
// byte (low bits) and the VM fault code (high bits). Host helpers retain their
// ordinary i8 status. A guest Err/Some/enum tag is a successful VM return.
pub(super) fn call_fault(builder: &mut FunctionBuilder, control: ClifVal) -> ClifVal {
    if builder.func.dfg.value_type(control) == types::I16 {
        let status = builder.ins().ushr_imm(control, 8);
        builder.ins().ireduce(types::I8, status)
    } else {
        control
    }
}

pub(super) fn internal_signature(module: &JITModule, func: &Function) -> Result<Signature, String> {
    let mut sig = Signature::new(CallConv::Fast);
    // (ctx_ptr, remaining depth, arg_slots...)
    sig.params.push(AbiParam::new(module.target_config().pointer_type()));
    sig.params.push(AbiParam::new(types::I64));
    if direct_arguments(func)? {
        for p in &func.signature.parameters {
            let layout = ShapeLayout::of(p).ok_or("unsupported parameter shape")?;
            for ty in layout.slots {
                sig.params.push(AbiParam::new(ty));
            }
        }
    }
    let abi = ReturnAbi::of(func);
    sig.returns.push(AbiParam::new(if abi == ReturnAbi::ByteAndWord { types::I16 } else { types::I8 }));
    if abi != ReturnAbi::Scratch {
        sig.returns.push(AbiParam::new(types::I64));
    }
    Ok(sig)
}

pub(super) fn compile_trampoline(
    module: &mut JITModule,
    ctx: &mut Context,
    func: &Function,
    internal_id: FuncId,
) -> Result<FuncId, String> {
    let ptr_ty = module.target_config().pointer_type();
    let mut sig = module.make_signature();
    sig.params.push(AbiParam::new(ptr_ty));
    sig.params.push(AbiParam::new(types::I64));
    sig.returns.push(AbiParam::new(types::I32));
    let tramp_id = module
        .declare_function(&format!("__cel_jit_tramp_{}", func.name), Linkage::Local, &sig)
        .map_err(|e| format!("declare trampoline {}: {e}", func.name))?;

    module.clear_context(ctx);
    ctx.func.signature = sig;
    let internal_ref = module.declare_func_in_func(internal_id, &mut ctx.func);

    let mut fn_ctx = FunctionBuilderContext::new();
    let mut builder = FunctionBuilder::new(&mut ctx.func, &mut fn_ctx);
    let entry = builder.create_block();
    builder.append_block_params_for_function_params(entry);
    builder.switch_to_block(entry);
    builder.seal_block(entry);

    let ctx_ptr = builder.block_params(entry)[0];
    let init_rem = builder.block_params(entry)[1];
    let mut call_args = vec![ctx_ptr, init_rem];
    let mut slot_idx = 0i32;
    if direct_arguments(func)? {
        for p in &func.signature.parameters {
            let layout = ShapeLayout::of(p).ok_or("unsupported parameter shape")?;
            for ty in layout.slots {
                let raw = load_slot(&mut builder, ctx_ptr, OFF_ARG_SLOTS, slot_idx * 8);
                call_args.push(unpack_slot_from_i64(&mut builder, raw, ty));
                slot_idx += 1;
            }
        }
    }

    let saved = fuel_register::enter(&mut builder, ctx_ptr);
    let call = builder.ins().call(internal_ref, &call_args);
    fuel_register::leave(&mut builder, ctx_ptr, saved);
    let results: Vec<ClifVal> = builder.inst_results(call).to_vec();
    let status = call_fault(&mut builder, results[0]);
    match ReturnAbi::of(func) {
        ReturnAbi::ByteAndWord => {
            let byte = builder.ins().ireduce(types::I8, results[0]);
            store_slots(&mut builder, ctx_ptr, OFF_RET_SLOTS, &[byte, results[1]], &[types::I8, types::I64]);
        }
        ReturnAbi::Word => store_slot(&mut builder, ctx_ptr, OFF_RET_SLOTS, 0, results[1]),
        ReturnAbi::Scratch => {}
    }
    let status_i32 = builder.ins().uextend(types::I32, status);
    builder.ins().return_(&[status_i32]);
    builder.finalize();

    module
        .define_function(tramp_id, ctx)
        .map_err(|e| format!("define trampoline {}: {e}", func.name))?;
    module.clear_context(ctx);
    Ok(tramp_id)
}

fn guard_stack(builder: &mut FunctionBuilder, params: &[ClifVal], trampoline: FuncRef,
    grow: MeteredImport, abi: ReturnAbi, fault: Block) {
    let (ctx, remaining) = (params[0], params[1]);
    let floor = builder.ins().load(types::I64, MemFlags::trusted(), ctx, OFF_STACK_FLOOR);
    // The cold path handles both physical growth and zero guest depth.
    let boundary = builder.ins().icmp(IntCC::UnsignedLessThanOrEqual, remaining, floor);
    let grow_block = builder.create_block();
    let ready = builder.create_block();
    builder.set_cold_block(grow_block);
    builder.ins().brif(boundary, grow_block, &[], ready, &[]);
    builder.switch_to_block(grow_block);
    // Wide signatures already use argument scratch. Spill direct arguments
    // only on the cold edge, before any guest prologue or effect.
    for (slot, &value) in params[2..].iter().enumerate() {
        let ty = builder.func.dfg.value_type(value);
        let raw = pack_slot_to_i64(builder, value, ty);
        store_slot(builder, ctx, OFF_ARG_SLOTS, (slot * 8) as i32, raw);
    }
    let ptr = builder.func.dfg.value_type(ctx);
    let target = builder.ins().func_addr(ptr, trampoline);
    let call = grow.call(builder, &[ctx, remaining, target]);
    let status = builder.inst_results(call)[0];
    let status = builder.ins().ireduce(types::I8, status);
    let success = builder.create_block();
    builder.ins().brif(status, fault, &[status], success, &[]);
    builder.switch_to_block(success);
    grow.counter.write_abi(builder, ctx);
    match abi {
        ReturnAbi::Scratch => { builder.ins().return_(&[status]); }
        ReturnAbi::Word => {
            let word = load_slot(builder, ctx, OFF_RET_SLOTS, 0);
            builder.ins().return_(&[status, word]);
        }
        ReturnAbi::ByteAndWord => {
            let byte = load_slot(builder, ctx, OFF_RET_SLOTS, 0);
            let tag = builder.ins().ireduce(types::I16, byte);
            let word = load_slot(builder, ctx, OFF_RET_SLOTS, 8);
            builder.ins().return_(&[tag, word]);
        }
    }
    builder.switch_to_block(ready);
}

pub(super) fn charge_block(builder: &mut FunctionBuilder, ctx_ptr: ClifVal, block_cost: u64, safepoint: MeteredImport, fault_block: Block) {
    if block_cost == 0 {
        return;
    }
    let new_slice = safepoint.counter.subtract(builder, block_cost);
    let need_sp = builder.ins().icmp_imm(IntCC::SignedLessThan, new_slice, 0);
    let sp_block = builder.create_block();
    builder.set_cold_block(sp_block);
    let body_block = builder.create_block();
    builder.ins().brif(need_sp, sp_block, &[], body_block, &[]);

    builder.switch_to_block(sp_block);
    let sp_call = safepoint.call(builder, &[ctx_ptr]);
    let sp_status = builder.inst_results(sp_call)[0];
    let sp_failed = builder.ins().icmp_imm(IntCC::NotEqual, sp_status, 0);
    builder.ins().brif(sp_failed, fault_block, &[sp_status], body_block, &[]);

    builder.switch_to_block(body_block);
}

// peak_depth stores the minimum remaining budget. Zero remaining must also
// take the slow branch, so ordinary calls need only one depth comparison.
pub(super) fn enter_frame(builder: &mut FunctionBuilder, ctx_ptr: ClifVal, remaining: ClifVal, fault: Block, guarded: bool) -> ClifVal {
    let minimum = builder.ins().load(types::I64, MemFlags::trusted(), ctx_ptr, OFF_PEAK_DEPTH);
    let at_peak = builder.ins().icmp(IntCC::UnsignedLessThanOrEqual, remaining, minimum);
    let update = builder.create_block();
    let ready = builder.create_block();
    builder.set_cold_block(update);
    let next = builder.ins().iadd_imm(remaining, -1);
    builder.ins().brif(at_peak, update, &[], ready, &[]);
    builder.switch_to_block(update);
    if !guarded {
        let exhausted = builder.ins().icmp_imm(IntCC::Equal, remaining, 0);
        super::ops::trap_if(builder, exhausted, fault, FAULT_DEPTH);
    }
    builder.ins().store(MemFlags::trusted(), next, ctx_ptr, OFF_PEAK_DEPTH);
    builder.ins().jump(ready, &[]);
    builder.switch_to_block(ready);
    next
}

fn record_memory_peak(builder: &mut FunctionBuilder, ctx: ClifVal, live: ClifVal) {
    let ty = builder.func.dfg.value_type(ctx);
    let peak = builder.ins().load(ty, MemFlags::trusted(), ctx, super::OFF_MEMORY_PEAK);
    let peak = builder.ins().umax(peak, live);
    builder.ins().store(MemFlags::trusted(), peak, ctx, super::OFF_MEMORY_PEAK);
}

pub(super) fn start_scalar_tree(builder: &mut FunctionBuilder, ctx: ClifVal, remaining: ClifVal) {
    let ty = builder.func.dfg.value_type(ctx);
    let live = builder.ins().load(ty, MemFlags::trusted(), ctx, super::OFF_LIVE_BYTES);
    builder.ins().store(MemFlags::trusted(), remaining, ctx, super::OFF_SCALAR_NEXT_DEPTH);
    builder.ins().store(MemFlags::trusted(), live, ctx, super::OFF_SCALAR_PEAK_BYTES);
}

fn enter_scalar_recursion(builder: &mut FunctionBuilder, ctx: ClifVal, remaining: ClifVal, function: &Function, fault: Block, guarded: bool) -> ClifVal {
    let ty = builder.func.dfg.value_type(ctx);
    let bytes = super::logical_frame_bytes(function) as i64;
    let threshold = builder.ins().load(types::I64, MemFlags::trusted(), ctx, super::OFF_SCALAR_NEXT_DEPTH);
    let new_depth = builder.ins().icmp(IntCC::Equal, remaining, threshold);
    let next = builder.ins().iadd_imm(remaining, -1);
    let update = builder.create_block();
    let ready = builder.create_block();
    builder.set_cold_block(update);
    builder.ins().brif(new_depth, update, &[], ready, &[]);
    builder.switch_to_block(update);
    if !guarded {
        let exhausted = builder.ins().icmp_imm(IntCC::Equal, remaining, 0);
        super::ops::trap_if(builder, exhausted, fault, FAULT_DEPTH);
    }
    let minimum = builder.ins().load(types::I64, MemFlags::trusted(), ctx, OFF_PEAK_DEPTH);
    let minimum = builder.ins().umin(minimum, next);
    builder.ins().store(MemFlags::trusted(), minimum, ctx, OFF_PEAK_DEPTH);
    let parent = builder.ins().load(ty, MemFlags::trusted(), ctx, super::OFF_SCALAR_PEAK_BYTES);
    let limit = builder.ins().load(ty, MemFlags::trusted(), ctx, super::OFF_MEMORY_LIMIT);
    let available = builder.ins().isub(limit, parent);
    let exceeded = builder.ins().icmp_imm(IntCC::UnsignedLessThan, available, bytes);
    super::ops::trap_if(builder, exceeded, fault, super::FAULT_MEMORY);
    let total = builder.ins().iadd_imm(parent, bytes);
    builder.ins().store(MemFlags::trusted(), total, ctx, super::OFF_SCALAR_PEAK_BYTES);
    builder.ins().store(MemFlags::trusted(), next, ctx, super::OFF_SCALAR_NEXT_DEPTH);
    record_memory_peak(builder, ctx, total);
    builder.ins().jump(ready, &[]);
    builder.switch_to_block(ready);
    next
}

// The callee must fit beside every still-active parent and all arena storage.
// A statically allocation-free leaf only needs a peak sample.
pub(super) fn reserve_frame(builder: &mut FunctionBuilder, ctx: ClifVal, fault: Block, function: &Function, keep_live: bool) {
    let bytes = super::logical_frame_bytes(function) as i64;
    if bytes == 0 { return; }
    let ty = builder.func.dfg.value_type(ctx);
    let live = builder.ins().load(ty, MemFlags::trusted(), ctx, super::OFF_LIVE_BYTES);
    let limit = builder.ins().load(ty, MemFlags::trusted(), ctx, super::OFF_MEMORY_LIMIT);
    let available = builder.ins().isub(limit, live);
    let exceeded = builder.ins().icmp_imm(IntCC::UnsignedLessThan, available, bytes);
    super::ops::trap_if(builder, exceeded, fault, super::FAULT_MEMORY);
    let total = builder.ins().iadd_imm(live, bytes);
    if keep_live {
        builder.ins().store(MemFlags::trusted(), total, ctx, super::OFF_LIVE_BYTES);
    } else {
        record_memory_peak(builder, ctx, total);
    }
}

fn release_frame(builder: &mut FunctionBuilder, ctx: ClifVal, function: &Function) {
    let bytes = super::logical_frame_bytes(function) as i64;
    if bytes == 0 { return; }
    let ty = builder.func.dfg.value_type(ctx);
    let live = builder.ins().load(ty, MemFlags::trusted(), ctx, super::OFF_LIVE_BYTES);
    record_memory_peak(builder, ctx, live);
    let bytes_val = builder.ins().iconst(ty, bytes);
    let clamped = builder.ins().umax(live, bytes_val);
    let parent = builder.ins().isub(clamped, bytes_val);
    builder.ins().store(MemFlags::trusted(), parent, ctx, super::OFF_LIVE_BYTES);
}

pub(crate) fn inline_scalar_leaf(func: &Function) -> bool {
    let [block] = func.blocks.as_slice() else { return false };
    block.fault_target.is_none() && !func.recoverable && func.captures.is_empty()
        && block.operations.len() <= 20 && matches!(block.exit, Some(Exit::Return(_)))
        && func.kinds.iter().all(|s| matches!(s, ValueShape::U64 | ValueShape::I64 | ValueShape::Bool))
        && block.operations.iter().all(|op| matches!(op, Op::Const{..} | Op::Binary{..} | Op::Unary{..} | Op::Equal{..}))
}

pub(crate) fn is_pure_copy_leaf(f: &Function) -> bool {
    if f.blocks.iter().any(|b| b.fault_target.is_some()) || f.recoverable
        || !f.captures.is_empty()
        || f.signature.result.is_none()
        || f.blocks.len() > 16
        || !f.kinds.iter().all(|s| s.is_copy_value() && !super::needs_deep_clone(s))
        || f.blocks.iter().map(|b| b.operations.len()).sum::<usize>() > 64
    {
        return false;
    }
    for (i, b) in f.blocks.iter().enumerate() {
        let forward = match b.exit {
            Some(Exit::Jump(t)) => t.0 > i,
            Some(Exit::Branch { yes, no, .. }) => yes.0 > i && no.0 > i,
            Some(Exit::Return(_) | Exit::Trap) => true,
            _ => false,
        };
        if !forward {
            return false;
        }
        let ops_ok = b.operations.iter().all(|op| {
            matches!(
                op,
                Op::Const { .. }
                    | Op::Phi { .. }
                    | Op::Clone { .. }
                    | Op::Field { .. }
                    | Op::Extract { .. }
                    | Op::Test { .. }
                    | Op::Make { .. }
                    | Op::Record { .. }
                    | Op::Binary { .. }
                    | Op::Unary { .. }
                    | Op::Equal { .. }
            )
        });
        if !ops_ok {
            return false;
        }
    }
    true
}

const INLINE_BUDGET: usize = 640;

fn inline_match_leaf(f: &Function) -> bool {
    if f.blocks.iter().any(|b| b.fault_target.is_some()) || f.recoverable
        || !f.captures.is_empty()
        || f.signature.result.is_none()
        || f.blocks.len() > 32
        || !f.kinds.iter().all(|s| {
            (s.is_copy_value() && !super::needs_deep_clone(s))
                || matches!(s, ValueShape::Text | ValueShape::HeapText | ValueShape::Binary)
        })
        || f.blocks.iter().map(|b| b.operations.len()).sum::<usize>() > 128
    {
        return false;
    }
    let mut slice_dests: std::collections::HashSet<Reg> = std::collections::HashSet::new();
    for (i, b) in f.blocks.iter().enumerate() {
        let forward = match b.exit {
            Some(Exit::Jump(t)) => t.0 > i,
            Some(Exit::Branch { yes, no, .. }) => yes.0 > i && no.0 > i,
            Some(Exit::Return(_) | Exit::Trap) => true,
            _ => false,
        };
        if !forward {
            return false;
        }
        for op in &b.operations {
            let ok = match op {
                Op::Const { .. }
                | Op::Phi { .. }
                | Op::Field { .. }
                | Op::Extract { .. }
                | Op::Test { .. }
                | Op::Make { .. }
                | Op::Record { .. }
                | Op::Binary { .. }
                | Op::Unary { .. }
                | Op::Equal { .. } => true,
                Op::Clone { source, .. } => f.kinds[source.0] != ValueShape::Binary,
                Op::Len { source, .. } | Op::Index { source, .. } => {
                    f.kinds[source.0] == ValueShape::Binary
                }
                Op::Slice { dest, source, .. } => {
                    if f.kinds[source.0] == ValueShape::Binary
                        && f.kinds[dest.0] == ValueShape::Binary
                    {
                        slice_dests.insert(*dest);
                        true
                    } else {
                        false
                    }
                }
                Op::Call { dest, name, args } => {
                    celc_mir::const_table::is_const_table(name)
                        && args.len() == 1
                        && ShapeLayout::of(&f.kinds[args[0].0]).is_some_and(|l| l.slots.len() == 1)
                        && ShapeLayout::of(&f.kinds[dest.0]).is_some_and(|l| l.slots.len() == 1)
                }
                _ => false,
            };
            if !ok {
                return false;
            }
        }
    }
    if !slice_dests.is_empty() {
        for b in &f.blocks {
            if let Some(Exit::Return(r)) = b.exit {
                if slice_dests.contains(&r) {
                    return false;
                }
            }
            for op in &b.operations {
                match op {
                    Op::Len { source, .. } | Op::Index { source, .. }
                        if slice_dests.contains(source) => {}
                    _ => {
                        if celc_mir::nested::operand_iter(op).any(|r| slice_dests.contains(&r)) {
                            return false;
                        }
                    }
                }
            }
        }
    }
    true
}

fn inline_binary_constructor_leaf(f: &Function) -> bool {
    let [blk] = f.blocks.as_slice() else { return false };
    if f.recoverable
        || !f.captures.is_empty()
        || f.signature.result != Some(ValueShape::Binary)
        || blk.operations.len() > 24
    {
        return false;
    }
    let Some(Exit::Return(ret)) = blk.exit else { return false };
    let mut bin_lens: HashMap<Reg, usize> = HashMap::new();
    for op in &blk.operations {
        match op {
            Op::Const { dest, value } => {
                if let celc_mir::sum_layout::Value::Bytes(bytes) = value {
                    if bytes.len() > 8 {
                        return false;
                    }
                    bin_lens.insert(*dest, bytes.len());
                }
            }
            Op::Binary { .. } | Op::Unary { .. } | Op::Equal { .. } => {}
            Op::Clone { dest, source } => {
                if f.kinds[source.0] == ValueShape::Binary {
                    let Some(&n) = bin_lens.get(source) else { return false };
                    bin_lens.insert(*dest, n);
                } else if !f.kinds[source.0].is_copy_value() {
                    return false;
                }
            }
            Op::BinaryNew { dest } => {
                bin_lens.insert(*dest, 0);
            }
            Op::BinaryPush { dest, source, .. } => {
                let Some(&n) = bin_lens.get(source) else { return false };
                if n + 1 > 8 {
                    return false;
                }
                bin_lens.insert(*dest, n + 1);
            }
            Op::BinaryConcat { dest, left, right } => {
                let (Some(&ln), Some(&rn)) = (bin_lens.get(left), bin_lens.get(right)) else {
                    return false;
                };
                if ln + rn > 8 {
                    return false;
                }
                bin_lens.insert(*dest, ln + rn);
            }
            _ => return false,
        }
    }
    bin_lens.get(&ret).is_some_and(|&n| (1..=8).contains(&n))
}

fn inline_binary_loop_leaf(f: &Function, functions: &HashMap<&str, &Function>) -> bool {
    if f.recoverable
        || !f.captures.is_empty()
        || !crate::jit_fuel::ordinary(f)
        || f.blocks.len() < 2
        || f.blocks.len() > 6
    {
        return false;
    }
    let total_ops: usize = f.blocks.iter().map(|b| b.operations.len()).sum();
    if total_ops > 32 {
        return false;
    }
    if !f.signature.result.as_ref().is_some_and(|r| r.is_copy_value()) {
        return false;
    }
    let mut has_binary_param = false;
    for &p in &f.parameters {
        if f.kinds[p.0] == ValueShape::Binary {
            has_binary_param = true;
        } else if !f.kinds[p.0].is_copy_value() {
            return false;
        }
    }
    if !has_binary_param {
        return false;
    }
    for b in &f.blocks {
        if !matches!(
            b.exit,
            Some(Exit::Jump(_) | Exit::Branch { .. } | Exit::Return(_) | Exit::Trap)
        ) {
            return false;
        }
        for op in &b.operations {
            let ok = match op {
                Op::Const { .. } | Op::Binary { .. } | Op::Unary { .. } | Op::Equal { .. } => true,
                Op::Phi { dest, sources } => {
                    f.kinds[dest.0].is_copy_value()
                        || (f.kinds[dest.0] == ValueShape::Binary && {
                            let mut root: Option<Reg> = None;
                            let mut ok_phi = true;
                            for &(_, s) in sources {
                                if s == *dest {
                                    continue;
                                }
                                if !f.parameters.contains(&s) {
                                    ok_phi = false;
                                    break;
                                }
                                match root {
                                    None => root = Some(s),
                                    Some(prev) if prev == s => {}
                                    Some(_) => {
                                        ok_phi = false;
                                        break;
                                    }
                                }
                            }
                            ok_phi && root.is_some()
                        })
                }
                Op::Clone { source, .. } => f.kinds[source.0].is_copy_value(),
                Op::Len { source, .. } | Op::Index { source, .. } => {
                    f.kinds[source.0] == ValueShape::Binary
                }
                Op::Call { name, .. } => {
                    name != &f.name
                        && functions
                            .get(name.as_str())
                            .is_some_and(|callee| inline_scalar_leaf(callee))
                }
                _ => false,
            };
            if !ok {
                return false;
            }
        }
    }
    true
}

fn leaf_is_alloc_free(leaf: &Function, functions: &HashMap<&str, &Function>) -> bool {
    leaf.blocks.iter().flat_map(|b| &b.operations).all(|lop| match lop {
        Op::Phi { .. } | Op::Binary { .. } | Op::Unary { .. }
        | Op::Equal { .. } | Op::Record { .. } | Op::Field { .. }
        | Op::Test { .. } | Op::Extract { .. } | Op::Len { .. } => true,
        Op::Const { dest, .. } | Op::Make { dest, .. } => {
            !super::has_indirect_enum_variant(&leaf.kinds[dest.0])
        }
        Op::Clone { source, .. } => {
            leaf.kinds[source.0].is_copy_value() && !super::needs_deep_clone(&leaf.kinds[source.0])
        }
        Op::Index { source, .. } => match &leaf.kinds[source.0] {
            ValueShape::Binary => true,
            ValueShape::Vector(e) | ValueShape::Array(e, _) | ValueShape::Slice(e) => e.is_copy_value(),
            _ => false,
        },
        Op::Slice { source, dest, .. } => {
            leaf.kinds[source.0] == ValueShape::Binary && leaf.kinds[dest.0] == ValueShape::Binary
        }
        Op::Call { name, .. } => {
            name != &leaf.name
                && functions
                    .get(name.as_str())
                    .is_some_and(|callee| inline_scalar_leaf(callee))
        }
        _ => false,
    })
}

fn inline_leaf_cost(leaf: &Function, functions: &HashMap<&str, &Function>) -> Option<usize> {
    (inline_scalar_leaf(leaf)
        || celc_mir::nested::small_aggregate_leaf(leaf)
        || inline_match_leaf(leaf)
        || inline_binary_constructor_leaf(leaf)
        || inline_binary_loop_leaf(leaf, functions))
        .then(|| leaf.blocks.iter().map(|b| 1 + b.operations.len()).sum())
}

// A successful inline admission remains valid while the caller's live bytes
// and depth are fixed. Reset the cached variable whenever an allocating op or
// non-inline call runs so allocation-free loops still reuse admission across
// iterations even when setup or outer blocks allocate.
fn can_cache_inline_frames(
    func: &Function,
    schedule: &crate::jit_fuel::Schedule,
    functions: &HashMap<&str, &Function>,
    callees: &HashMap<String, FuncRef>,
    elided_clones: &std::collections::HashSet<Reg>,
    binary_slice_plan: &BinarySlicePlan,
    ephemeral_packed_regs: &std::collections::HashSet<Reg>,
) -> bool {
    if callees.is_empty()
        || !crate::jit_fuel::ordinary(func)
        || !schedule.headers.iter().skip(1).any(|&is_loop| is_loop)
    {
        return false;
    }
    let n = func.blocks.len();
    let mut block_alloc_free = vec![true; n];
    let mut block_has_inline_call = vec![false; n];
    for (b_idx, block) in func.blocks.iter().enumerate() {
        for (op_idx, op) in block.operations.iter().enumerate() {
            let alloc_free = match op {
                Op::Phi { .. } | Op::Binary { .. } | Op::Unary { .. }
                | Op::Equal { .. } | Op::Record { .. } | Op::Field { .. }
                | Op::Test { .. } | Op::Extract { .. } | Op::Len { .. } => true,
                Op::Const { dest, .. } | Op::Make { dest, .. } => {
                    !super::has_indirect_enum_variant(&func.kinds[dest.0])
                }
                Op::Clone { dest, source } => {
                    (func.kinds[source.0].is_copy_value()
                        && !super::needs_deep_clone(&func.kinds[source.0]))
                        || elided_clones.contains(dest)
                }
                Op::Index { source, .. } => match &func.kinds[source.0] {
                    ValueShape::Binary => true,
                    ValueShape::Vector(e) | ValueShape::Array(e, _) | ValueShape::Slice(e) => {
                        e.is_copy_value()
                    }
                    _ => false,
                },
                Op::Slice { .. } => binary_slice_plan.ephemeral.contains(&(b_idx, op_idx)),
                Op::Call { dest, name, .. } if callees.contains_key(name) => {
                    if let Some(leaf) = functions.get(name.as_str()) {
                        if inline_leaf_cost(leaf, functions).is_some()
                            && (leaf_is_alloc_free(leaf, functions)
                                || ephemeral_packed_regs.contains(dest))
                        {
                            block_has_inline_call[b_idx] = true;
                            true
                        } else {
                            false
                        }
                    } else {
                        false
                    }
                }
                _ => false,
            };
            if !alloc_free {
                block_alloc_free[b_idx] = false;
                break;
            }
        }
    }
    // Only enable frame-admission caching when an allocation-free inlineable call
    // lies on a CFG cycle consisting entirely of allocation-free blocks; otherwise
    // the cached variable would be reset on every iteration and only add overhead.
    let mut visited = vec![false; n];
    let mut stack = Vec::new();
    for start in 0..n {
        if !block_alloc_free[start] || !block_has_inline_call[start] {
            continue;
        }
        visited.fill(false);
        stack.clear();
        let push_succs = |b: usize, stack: &mut Vec<usize>| {
            if let Some(ft) = func.blocks[b].fault_target {
                stack.push(ft.0);
            }
            match func.blocks[b].exit {
                Some(Exit::Jump(t)) => stack.push(t.0),
                Some(Exit::Branch { yes, no, .. }) => {
                    stack.push(yes.0);
                    stack.push(no.0);
                }
                _ => {}
            }
        };
        push_succs(start, &mut stack);
        while let Some(cur) = stack.pop() {
            if cur == start {
                return true;
            }
            if !block_alloc_free[cur] || visited[cur] {
                continue;
            }
            visited[cur] = true;
            push_succs(cur, &mut stack);
        }
    }
    false
}

fn admit_inline_frame(
    builder: &mut FunctionBuilder,
    ctx: ClifVal,
    depth: ClifVal,
    fault: Block,
    leaf: &Function,
    previous: Option<usize>,
    cached: Option<Variable>,
) {
    let bytes = super::logical_frame_bytes(leaf);
    if previous.is_some_and(|admitted| bytes <= admitted) {
        return;
    }
    let ready = cached.map(|cached| {
        // Zero means no call has yet reported its depth or memory peak.
        let credit = builder.use_var(cached);
        let enough = builder.ins().icmp_imm(IntCC::UnsignedGreaterThanOrEqual, credit, bytes.max(1) as i64);
        let check = builder.create_block();
        let ready = builder.create_block();
        builder.set_cold_block(check);
        builder.ins().brif(enough, ready, &[], check, &[]);
        builder.switch_to_block(check);
        (cached, ready)
    });
    if previous.is_none() {
        enter_frame(builder, ctx, depth, fault, false);
    }
    reserve_frame(builder, ctx, fault, leaf, false);
    if let Some((cached, ready)) = ready {
        let credit = builder.ins().iconst(types::I64, bytes.max(1) as i64);
        builder.def_var(cached, credit);
        builder.ins().jump(ready, &[]);
        builder.switch_to_block(ready);
    }
}

fn emit_inline_const_table(
    builder: &mut FunctionBuilder,
    ctx_ptr: ClifVal,
    fault_block: Block,
    helpers: &mut RuntimeHelperRefs<'_>,
    id: u32,
    spec: super::host_call::InlineConstTable,
    raw_arg: ClifVal,
    res_ty: cranelift_codegen::ir::Type,
) -> ClifVal {
    let arg_ty = builder.func.dfg.value_type(raw_arg);
    let key = pack_slot_to_i64(builder, raw_arg, arg_ty);
    match spec {
        super::host_call::InlineConstTable::DenseScalar { min, signed_key, ptr, len, default_val } => {
            let min_v = builder.ins().iconst(types::I64, min);
            let ge_cc = if signed_key { IntCC::SignedGreaterThanOrEqual } else { IntCC::UnsignedGreaterThanOrEqual };
            let ge_min = builder.ins().icmp(ge_cc, key, min_v);
            let delta = builder.ins().isub(key, min_v);
            let len_v = builder.ins().iconst(types::I64, len as i64);
            let lt_len = builder.ins().icmp(IntCC::UnsignedLessThan, delta, len_v);
            let in_bounds = builder.ins().band(ge_min, lt_len);
            let hit_blk = builder.create_block();
            let miss_blk = builder.create_block();
            let merge_blk = builder.create_block();
            builder.append_block_param(merge_blk, types::I64);
            builder.ins().brif(in_bounds, hit_blk, &[], miss_blk, &[]);

            builder.switch_to_block(hit_blk);
            let ptr_ty = builder.func.dfg.value_type(ctx_ptr);
            let base = builder.ins().iconst(ptr_ty, ptr as i64);
            let byte_off = builder.ins().ishl_imm(delta, 3);
            let addr = builder.ins().iadd(base, byte_off);
            let loaded = builder.ins().load(types::I64, MemFlags::trusted(), addr, 0);
            builder.ins().jump(merge_blk, &[loaded]);

            builder.switch_to_block(miss_blk);
            let def_v = builder.ins().iconst(types::I64, default_val as i64);
            builder.ins().jump(merge_blk, &[def_v]);

            builder.switch_to_block(merge_blk);
            let raw = builder.block_params(merge_blk)[0];
            unpack_slot_from_i64(builder, raw, res_ty)
        }
        super::host_call::InlineConstTable::OpenHashScalar { ptr, shift, empty_key, default_val } => {
            let hash = builder.ins().imul_imm(key, 0x517c_c1b7_2722_0a95u64 as i64);
            let slot = builder.ins().ushr_imm(hash, i64::from(shift));
            let ptr_ty = builder.func.dfg.value_type(ctx_ptr);
            let base = builder.ins().iconst(ptr_ty, ptr as i64);
            let byte_off = builder.ins().ishl_imm(slot, 4);
            let entry_addr = builder.ins().iadd(base, byte_off);
            let k0 = builder.ins().load(types::I64, MemFlags::trusted(), entry_addr, 0);
            let empty_v = builder.ins().iconst(types::I64, empty_key as i64);
            let is_empty = builder.ins().icmp(IntCC::Equal, k0, empty_v);

            let check_hit_blk = builder.create_block();
            let hit_blk = builder.create_block();
            let miss_blk = builder.create_block();
            let slow_blk = builder.create_block();
            builder.set_cold_block(slow_blk);
            let merge_blk = builder.create_block();
            builder.append_block_param(merge_blk, types::I64);
            builder.ins().brif(is_empty, miss_blk, &[], check_hit_blk, &[]);

            builder.switch_to_block(check_hit_blk);
            let is_hit = builder.ins().icmp(IntCC::Equal, k0, key);
            builder.ins().brif(is_hit, hit_blk, &[], slow_blk, &[]);

            builder.switch_to_block(hit_blk);
            let v0 = builder.ins().load(types::I64, MemFlags::trusted(), entry_addr, 8);
            builder.ins().jump(merge_blk, &[v0]);

            builder.switch_to_block(miss_blk);
            let def_v = builder.ins().iconst(types::I64, default_val as i64);
            builder.ins().jump(merge_blk, &[def_v]);

            builder.switch_to_block(slow_blk);
            store_slot(builder, ctx_ptr, OFF_ARG_SLOTS, 0, key);
            let id_v = builder.ins().iconst(types::I32, i64::from(id));
            let call = helpers.call_host_call(builder, &[ctx_ptr, id_v]);
            let status = builder.inst_results(call)[0];
            let slow_ok = builder.create_block();
            builder.ins().brif(status, fault_block, &[status], slow_ok, &[]);
            builder.switch_to_block(slow_ok);
            let slow_raw = load_slot(builder, ctx_ptr, OFF_RET_SLOTS, 0);
            builder.ins().jump(merge_blk, &[slow_raw]);

            builder.switch_to_block(merge_blk);
            let raw = builder.block_params(merge_blk)[0];
            unpack_slot_from_i64(builder, raw, res_ty)
        }
    }
}

fn try_emit_branchless_scalar_leaf(
    builder: &mut FunctionBuilder,
    leaf: &Function,
    values: &mut [Vec<ClifVal>],
    constants: &mut [Option<u64>],
    leaf_safe_ops: &std::collections::HashSet<Reg>,
    ctx: ClifVal,
    fault: Block,
    helpers: &mut RuntimeHelperRefs<'_>,
    texts: &mut Vec<String>,
    const_bytes: &mut Vec<std::sync::Arc<[u8]>>,
    shapes: &mut Vec<ValueShape>,
) -> Result<Option<Vec<ClifVal>>, String> {
    use celc_mir::nested::{Binary, Unary};
    use celc_parser::bitwise::Bitwise;

    if leaf.blocks.len() < 2 || leaf.blocks.len() > 16 {
        return Ok(None);
    }
    let Some(res_shape) = leaf.signature.result.as_ref() else {
        return Ok(None);
    };
    let is_scalar = |s: &ValueShape| {
        matches!(s, ValueShape::U64 | ValueShape::I64 | ValueShape::Bool | ValueShape::Float(_) | ValueShape::Narrow(_))
    };
    if !is_scalar(res_shape) {
        return Ok(None);
    }
    let mut preds = vec![0usize; leaf.blocks.len()];
    for blk in &leaf.blocks {
        match blk.exit {
            Some(Exit::Jump(t)) => preds[t.0] += 1,
            Some(Exit::Branch { yes, no, .. }) => {
                preds[yes.0] += 1;
                preds[no.0] += 1;
            }
            Some(Exit::Return(_)) => {}
            _ => return Ok(None),
        }
    }
    if preds.iter().skip(1).any(|&p| p > 1) {
        return Ok(None);
    }
    let mut local_consts: HashMap<Reg, u64> = HashMap::new();
    for (r, c) in constants.iter().enumerate() {
        if let Some(v) = *c {
            local_consts.insert(Reg(r), v);
        }
    }
    for blk in &leaf.blocks {
        for op in &blk.operations {
            let pure = match op {
                Op::Const { dest, value } => {
                    if !is_scalar(&leaf.kinds[dest.0]) {
                        false
                    } else {
                        match value {
                            celc_mir::sum_layout::Value::U64(v) => { local_consts.insert(*dest, *v); true }
                            celc_mir::sum_layout::Value::I64(v) => { local_consts.insert(*dest, *v as u64); true }
                            celc_mir::sum_layout::Value::Bool(v) => { local_consts.insert(*dest, u64::from(*v)); true }
                                                        _ => false,
                        }
                    }
                }
                Op::Clone { source, .. } => is_scalar(&leaf.kinds[source.0]),
                Op::Equal { left, .. } => is_scalar(&leaf.kinds[left.0]),
                Op::Unary { op: u_op, value, .. } => match u_op {
                    Unary::Not => matches!(leaf.kinds[value.0], ValueShape::Bool),
                    Unary::BitNot => matches!(leaf.kinds[value.0], ValueShape::U64 | ValueShape::I64),
                    Unary::ToU64Bits => matches!(
                        leaf.kinds[value.0],
                        ValueShape::U64 | ValueShape::I64 | ValueShape::Narrow(_)
                    ),
                    Unary::Neg => matches!(leaf.kinds[value.0], ValueShape::Float(_)),
                    _ => false,
                },
                Op::Binary { dest, op: b_op, left, right } => {
                    if leaf_safe_ops.contains(dest) {
                        true
                    } else if matches!(leaf.kinds[left.0], ValueShape::U64 | ValueShape::I64) {
                        match b_op {
                            Binary::Bits(Bitwise::And | Bitwise::Or | Bitwise::Xor)
                            | Binary::NotEqual
                            | Binary::Less
                            | Binary::LessEqual
                            | Binary::Greater
                            | Binary::GreaterEqual => true,
                            Binary::Bits(Bitwise::Left | Bitwise::Right) => {
                                local_consts.get(right).is_some_and(|&v| v < 64)
                            }
                            _ => false,
                        }
                    } else if matches!(leaf.kinds[left.0], ValueShape::Float(_)) {
                        matches!(
                            b_op,
                            Binary::Add | Binary::Subtract | Binary::Multiply | Binary::Divide
                                | Binary::NotEqual | Binary::Less | Binary::LessEqual
                                | Binary::Greater | Binary::GreaterEqual
                        )
                    } else {
                        false
                    }
                }
                _ => false,
            };
            if !pure {
                return Ok(None);
            }
        }
    }

    let schedule = crate::jit_fuel::Schedule::new(leaf, crate::jit_fuel::ordinary(leaf));
    charge_block(builder, ctx, schedule.costs[0], helpers.safepoint, fault);

    #[allow(clippy::too_many_arguments)]
    fn eval_tree(
        builder: &mut FunctionBuilder,
        leaf: &Function,
        b_idx: usize,
        values: &mut [Vec<ClifVal>],
        constants: &mut [Option<u64>],
        leaf_safe_ops: &std::collections::HashSet<Reg>,
        ctx: ClifVal,
        fault: Block,
        helpers: &mut RuntimeHelperRefs<'_>,
        texts: &mut Vec<String>,
        const_bytes: &mut Vec<std::sync::Arc<[u8]>>,
        shapes: &mut Vec<ValueShape>,
    ) -> Result<ClifVal, String> {
        let blk = &leaf.blocks[b_idx];
        for op in &blk.operations {
            if let Op::Binary { dest, op: bin_op, left, right } = op {
                if leaf_safe_ops.contains(dest) {
                    let a = values[left.0][0];
                    let b = values[right.0][0];
                    let val = match bin_op {
                        celc_mir::nested::Binary::Add => builder.ins().iadd(a, b),
                        celc_mir::nested::Binary::Subtract => builder.ins().isub(a, b),
                        celc_mir::nested::Binary::Multiply => builder.ins().imul(a, b),
                        celc_mir::nested::Binary::Divide | celc_mir::nested::Binary::Remainder => {
                            super::ops::lower_unchecked_u64_div_rem(builder, *bin_op, a, b, constants[right.0])
                        }
                        celc_mir::nested::Binary::Bits(celc_parser::bitwise::Bitwise::Left) => builder.ins().ishl(a, b),
                        celc_mir::nested::Binary::Bits(celc_parser::bitwise::Bitwise::Right) => builder.ins().ushr(a, b),
                        _ => unreachable!(),
                    };
                    values[dest.0] = vec![val];
                    continue;
                }
            }
            if let Op::Const { dest, value } = op {
                constants[dest.0] = match value {
                    celc_mir::sum_layout::Value::U64(n) => Some(*n),
                    celc_mir::sum_layout::Value::I64(n) => Some(*n as u64),
                    _ => None,
                };
            } else if let Op::Clone { dest, source } = op {
                constants[dest.0] = constants[source.0];
            }
            lower_op(builder, leaf, op, values, constants, ctx, fault, helpers, false, texts, const_bytes, shapes, Default::default())?;
        }
        match blk.exit {
            Some(Exit::Return(r)) => Ok(values[r.0][0]),
            Some(Exit::Jump(t)) => eval_tree(builder, leaf, t.0, values, constants, leaf_safe_ops, ctx, fault, helpers, texts, const_bytes, shapes),
            Some(Exit::Branch { condition, yes, no }) => {
                let cond = values[condition.0][0];
                let yv = eval_tree(builder, leaf, yes.0, values, constants, leaf_safe_ops, ctx, fault, helpers, texts, const_bytes, shapes)?;
                let nv = eval_tree(builder, leaf, no.0, values, constants, leaf_safe_ops, ctx, fault, helpers, texts, const_bytes, shapes)?;
                Ok(builder.ins().select(cond, yv, nv))
            }
            _ => Err("invalid branchless leaf exit".into()),
        }
    }

    let res = eval_tree(builder, leaf, 0, values, constants, leaf_safe_ops, ctx, fault, helpers, texts, const_bytes, shapes)?;
    Ok(Some(vec![res]))
}


#[allow(clippy::too_many_arguments)]
fn try_emit_branchless_packed_match_leaf(
    builder: &mut FunctionBuilder,
    leaf: &Function,
    args: &[Reg],
    values: &mut [Vec<ClifVal>],
    constants: &mut [Option<u64>],
    leaf_safe_ops: &std::collections::HashSet<Reg>,
    caller_packed_bins: &HashMap<Reg, (ClifVal, usize)>,
    ctx: ClifVal,
    fault: Block,
    helpers: &mut RuntimeHelperRefs<'_>,
) -> Result<Option<Vec<ClifVal>>, String> {
    if !inline_match_leaf(leaf) || leaf.blocks.len() < 2 || leaf.blocks.len() > 16 {
        return Ok(None);
    }
    let Some(res_shape) = leaf.signature.result.as_ref() else {
        return Ok(None);
    };
    if !matches!(res_shape, ValueShape::U64 | ValueShape::I64 | ValueShape::Bool) {
        return Ok(None);
    }
    let mut packed_param: Option<(Reg, ClifVal, usize)> = None;
    for (&param, &arg) in leaf.parameters.iter().zip(args) {
        if leaf.kinds[param.0] == ValueShape::Binary {
            let Some(&(packed, byte_len)) = caller_packed_bins.get(&arg) else {
                return Ok(None);
            };
            if packed_param.is_some() || byte_len > 8 {
                return Ok(None);
            }
            packed_param = Some((param, packed, byte_len));
        } else if !matches!(leaf.kinds[param.0], ValueShape::U64 | ValueShape::I64 | ValueShape::Bool) {
            return Ok(None);
        }
    }
    let Some((bin_param, packed_val, byte_len)) = packed_param else {
        return Ok(None);
    };
    // Verify acyclic DAG has zero Phis, zero Traps, and every op is 100% trap-free on `packed_val`.
    let leaf_guarded = celc_mir::vector_liveness::guarded_indices(leaf);
    let (u16_skip, u16_loads) = find_guarded_binary_u16_le_loads(leaf, &leaf_guarded);
    let mut const_map: HashMap<Reg, u64> = HashMap::new();
    for (r, c) in constants.iter().enumerate() {
        if let Some(v) = *c {
            const_map.insert(Reg(r), v);
        }
    }
    let mut bin_slice_offs: HashMap<Reg, u64> = HashMap::new();
    bin_slice_offs.insert(bin_param, 0);
    for blk in &leaf.blocks {
        match blk.exit {
            Some(Exit::Jump(_) | Exit::Branch { .. } | Exit::Return(_)) => {}
            _ => return Ok(None),
        }
        for op in &blk.operations {
            if let Some(d) = celc_mir::nested::defined_register_iter(op).next() {
                if u16_skip.contains(&d) {
                    continue;
                }
                if let Some(&(src_b, k_lo)) = u16_loads.get(&d) {
                    let Some(&base_off) = bin_slice_offs.get(&src_b) else {
                        return Ok(None);
                    };
                    if base_off.saturating_add(k_lo).saturating_add(2) > 8 {
                        return Ok(None);
                    }
                    continue;
                }
            }
            match op {
                Op::Phi { .. } => return Ok(None),
                Op::Const { dest, value } => match value {
                    celc_mir::sum_layout::Value::U64(v) => { const_map.insert(*dest, *v); }
                    celc_mir::sum_layout::Value::I64(v) => { const_map.insert(*dest, *v as u64); }
                    celc_mir::sum_layout::Value::Bool(b) => { const_map.insert(*dest, u64::from(*b)); }
                    _ => return Ok(None),
                },
                Op::Clone { dest, source } => {
                    if !matches!(leaf.kinds[source.0], ValueShape::U64 | ValueShape::I64 | ValueShape::Bool) {
                        return Ok(None);
                    }
                    if let Some(&c) = const_map.get(source) {
                        const_map.insert(*dest, c);
                    }
                }
                Op::Len { dest, source } => {
                    if *source != bin_param {
                        // Also allow Len on a known slice `end - start`
                        if !bin_slice_offs.contains_key(source) {
                            return Ok(None);
                        }
                    } else {
                        const_map.insert(*dest, byte_len as u64);
                    }
                }
                Op::Slice { dest, source, start, .. } => {
                    let Some(&base_off) = bin_slice_offs.get(source) else {
                        return Ok(None);
                    };
                    let Some(&s_off) = const_map.get(start) else {
                        return Ok(None);
                    };
                    let total_off = base_off.saturating_add(s_off);
                    if total_off > 8 {
                        return Ok(None);
                    }
                    bin_slice_offs.insert(*dest, total_off);
                }
                Op::Index { source, index, .. } => {
                    let Some(&base_off) = bin_slice_offs.get(source) else {
                        return Ok(None);
                    };
                    let Some(&idx_c) = const_map.get(index) else {
                        return Ok(None);
                    };
                    if base_off.saturating_add(idx_c) >= 8 {
                        return Ok(None);
                    }
                }
                Op::Equal { left, .. } => {
                    if !matches!(leaf.kinds[left.0], ValueShape::U64 | ValueShape::I64 | ValueShape::Bool) {
                        return Ok(None);
                    }
                }
                Op::Unary { op: uop, value, .. } => match uop {
                    celc_mir::nested::Unary::Not if leaf.kinds[value.0] == ValueShape::Bool => {}
                    celc_mir::nested::Unary::BitNot if matches!(leaf.kinds[value.0], ValueShape::U64 | ValueShape::I64) => {}
                    celc_mir::nested::Unary::ToU64Bits if matches!(
                        leaf.kinds[value.0],
                        ValueShape::U64 | ValueShape::I64 | ValueShape::Narrow(_)
                    ) => {}
                    _ => return Ok(None),
                },
                Op::Binary { dest, op: bop, left, right } => {
                    if !matches!(leaf.kinds[left.0], ValueShape::U64 | ValueShape::I64) {
                        return Ok(None);
                    }
                    if leaf_safe_ops.contains(dest) {
                        if *bop == celc_mir::nested::Binary::Add {
                            if let (Some(&a), Some(&b)) = (const_map.get(left), const_map.get(right)) {
                                if let Some(s) = a.checked_add(b) {
                                    const_map.insert(*dest, s);
                                }
                            }
                        }
                    } else {
                        match bop {
                            celc_mir::nested::Binary::Bits(
                                celc_parser::bitwise::Bitwise::And
                                | celc_parser::bitwise::Bitwise::Or
                                | celc_parser::bitwise::Bitwise::Xor,
                            )
                            | celc_mir::nested::Binary::NotEqual
                            | celc_mir::nested::Binary::Less
                            | celc_mir::nested::Binary::LessEqual
                            | celc_mir::nested::Binary::Greater
                            | celc_mir::nested::Binary::GreaterEqual => {}
                            celc_mir::nested::Binary::Bits(
                                celc_parser::bitwise::Bitwise::Left
                                | celc_parser::bitwise::Bitwise::Right,
                            ) if const_map.get(right).is_some_and(|&v| v < 64) => {}
                            _ => return Ok(None),
                        }
                    }
                }
                _ => return Ok(None),
            }
        }
    }

    let schedule = crate::jit_fuel::Schedule::new(leaf, crate::jit_fuel::ordinary(leaf));
    if schedule.costs.iter().skip(1).any(|&c| c != 0) {
        return Ok(None);
    }
    charge_block(builder, ctx, schedule.costs[0], helpers.safepoint, fault);

    let mut slice_len_vals: HashMap<Reg, ClifVal> = HashMap::new();
    slice_len_vals.insert(bin_param, builder.ins().iconst(types::I64, byte_len as i64));
    let mut memo: Vec<Option<ClifVal>> = vec![None; leaf.blocks.len()];

    #[allow(clippy::too_many_arguments)]
    fn eval_packed_dag(
        builder: &mut FunctionBuilder,
        leaf: &Function,
        b_idx: usize,
        packed_val: ClifVal,
        values: &mut [Vec<ClifVal>],
        const_map: &HashMap<Reg, u64>,
        bin_slice_offs: &HashMap<Reg, u64>,
        slice_len_vals: &mut HashMap<Reg, ClifVal>,
        leaf_safe_ops: &std::collections::HashSet<Reg>,
        u16_skip: &std::collections::HashSet<Reg>,
        u16_loads: &HashMap<Reg, (Reg, u64)>,
        memo: &mut [Option<ClifVal>],
    ) -> ClifVal {
        if let Some(cached) = memo[b_idx] {
            return cached;
        }
        let blk = &leaf.blocks[b_idx];
        for op in &blk.operations {
            if let Some(d) = celc_mir::nested::defined_register_iter(op).next() {
                if u16_skip.contains(&d) {
                    continue;
                }
                if let Some(&(src_b, k_lo)) = u16_loads.get(&d) {
                    let off = bin_slice_offs[&src_b] + k_lo;
                    let shifted = if off == 0 {
                        packed_val
                    } else {
                        builder.ins().ushr_imm(packed_val, (off * 8) as i64)
                    };
                    values[d.0] = vec![builder.ins().band_imm(shifted, 0xffff)];
                    continue;
                }
            }
            match op {
                Op::Const { dest, value } => {
                    let v = match value {
                        celc_mir::sum_layout::Value::U64(n) => builder.ins().iconst(types::I64, *n as i64),
                        celc_mir::sum_layout::Value::I64(n) => builder.ins().iconst(types::I64, *n),
                        celc_mir::sum_layout::Value::Bool(b) => builder.ins().iconst(types::I8, i64::from(*b)),
                        _ => unreachable!(),
                    };
                    values[dest.0] = vec![v];
                }
                Op::Clone { dest, source } => {
                    values[dest.0] = values[source.0].clone();
                }
                Op::Len { dest, source } => {
                    values[dest.0] = vec![slice_len_vals[source]];
                }
                Op::Slice { dest, start, end, .. } => {
                    let s_v = values[start.0][0];
                    let e_v = values[end.0][0];
                    let sub_len = builder.ins().isub(e_v, s_v);
                    slice_len_vals.insert(*dest, sub_len);
                }
                Op::Index { dest, source, index } => {
                    let off = bin_slice_offs[source] + const_map[index];
                    let shifted = if off == 0 {
                        packed_val
                    } else {
                        builder.ins().ushr_imm(packed_val, (off * 8) as i64)
                    };
                    values[dest.0] = vec![builder.ins().band_imm(shifted, 0xff)];
                }
                Op::Equal { dest, left, right } => {
                    let eq = builder.ins().icmp(IntCC::Equal, values[left.0][0], values[right.0][0]);
                    values[dest.0] = vec![eq];
                }
                Op::Unary { dest, op: uop, value } => {
                    let v = values[value.0][0];
                    let out = match uop {
                        celc_mir::nested::Unary::Not => builder.ins().bxor_imm(v, 1),
                        celc_mir::nested::Unary::BitNot => builder.ins().bnot(v),
                        celc_mir::nested::Unary::ToU64Bits => v,
                        _ => unreachable!(),
                    };
                    values[dest.0] = vec![out];
                }
                Op::Binary { dest, op: bop, left, right } => {
                    let a = values[left.0][0];
                    let b = values[right.0][0];
                    let signed = leaf.kinds[left.0] == ValueShape::I64;
                    let out = match bop {
                        celc_mir::nested::Binary::Add => builder.ins().iadd(a, b),
                        celc_mir::nested::Binary::Subtract => builder.ins().isub(a, b),
                        celc_mir::nested::Binary::Multiply => builder.ins().imul(a, b),
                        celc_mir::nested::Binary::Divide | celc_mir::nested::Binary::Remainder => {
                            debug_assert!(leaf_safe_ops.contains(dest));
                            super::ops::lower_unchecked_u64_div_rem(builder, *bop, a, b, const_map.get(right).copied())
                        }
                        celc_mir::nested::Binary::Bits(celc_parser::bitwise::Bitwise::And) => builder.ins().band(a, b),
                        celc_mir::nested::Binary::Bits(celc_parser::bitwise::Bitwise::Or) => builder.ins().bor(a, b),
                        celc_mir::nested::Binary::Bits(celc_parser::bitwise::Bitwise::Xor) => builder.ins().bxor(a, b),
                        celc_mir::nested::Binary::Bits(celc_parser::bitwise::Bitwise::Left) => builder.ins().ishl(a, b),
                        celc_mir::nested::Binary::Bits(celc_parser::bitwise::Bitwise::Right) => {
                            if signed { builder.ins().sshr(a, b) } else { builder.ins().ushr(a, b) }
                        }
                        celc_mir::nested::Binary::NotEqual => builder.ins().icmp(IntCC::NotEqual, a, b),
                        celc_mir::nested::Binary::Less => builder.ins().icmp(if signed { IntCC::SignedLessThan } else { IntCC::UnsignedLessThan }, a, b),
                        celc_mir::nested::Binary::LessEqual => builder.ins().icmp(if signed { IntCC::SignedLessThanOrEqual } else { IntCC::UnsignedLessThanOrEqual }, a, b),
                        celc_mir::nested::Binary::Greater => builder.ins().icmp(if signed { IntCC::SignedGreaterThan } else { IntCC::UnsignedGreaterThan }, a, b),
                        celc_mir::nested::Binary::GreaterEqual => builder.ins().icmp(if signed { IntCC::SignedGreaterThanOrEqual } else { IntCC::UnsignedGreaterThanOrEqual }, a, b),
                    };
                    values[dest.0] = vec![out];
                }
                _ => unreachable!(),
            }
        }
        let res = match blk.exit {
            Some(Exit::Return(r)) => values[r.0][0],
            Some(Exit::Jump(t)) => eval_packed_dag(
                builder, leaf, t.0, packed_val, values, const_map, bin_slice_offs, slice_len_vals,
                leaf_safe_ops, u16_skip, u16_loads, memo,
            ),
            Some(Exit::Branch { condition, yes, no }) => {
                let cv = values[condition.0][0];
                let yv = eval_packed_dag(
                    builder, leaf, yes.0, packed_val, values, const_map, bin_slice_offs, slice_len_vals,
                    leaf_safe_ops, u16_skip, u16_loads, memo,
                );
                let nv = eval_packed_dag(
                    builder, leaf, no.0, packed_val, values, const_map, bin_slice_offs, slice_len_vals,
                    leaf_safe_ops, u16_skip, u16_loads, memo,
                );
                if yv == nv { yv } else { builder.ins().select(cv, yv, nv) }
            }
            _ => unreachable!(),
        };
        memo[b_idx] = Some(res);
        res
    }

    let out = eval_packed_dag(
        builder, leaf, 0, packed_val, values, &const_map, &bin_slice_offs, &mut slice_len_vals,
        leaf_safe_ops, &u16_skip, &u16_loads, &mut memo,
    );
    Ok(Some(vec![out]))
}

#[allow(clippy::too_many_arguments)]
fn try_emit_unrolled_packed_binary_loop(
    builder: &mut FunctionBuilder,
    leaf: &Function,
    args: &[Reg],
    values: &mut [Vec<ClifVal>],
    constants: &mut [Option<u64>],
    leaf_safe_ops: &std::collections::HashSet<Reg>,
    caller_packed_bins: &HashMap<Reg, (ClifVal, usize)>,
    functions: &HashMap<&str, &Function>,
    caller_depth: ClifVal,
    ctx: ClifVal,
    fault: Block,
    helpers: &mut RuntimeHelperRefs<'_>,
    texts: &mut Vec<String>,
    const_bytes: &mut Vec<std::sync::Arc<[u8]>>,
    shapes: &mut Vec<ValueShape>,
) -> Result<Option<Vec<ClifVal>>, String> {
    if leaf.blocks.len() != 4 || !inline_binary_loop_leaf(leaf, functions) {
        return Ok(None);
    }
    let (b0, b1, b2, b3) = (&leaf.blocks[0], &leaf.blocks[1], &leaf.blocks[2], &leaf.blocks[3]);
    let Some(Exit::Jump(t0)) = b0.exit else { return Ok(None); };
    let Some(Exit::Branch { condition, yes, no }) = b1.exit else { return Ok(None); };
    let Some(Exit::Jump(t2)) = b2.exit else { return Ok(None); };
    let Some(Exit::Return(ret_reg)) = b3.exit else { return Ok(None); };
    if t0.0 != 1 || yes.0 != 2 || no.0 != 3 || t2.0 != 1 || !b3.operations.is_empty() {
        return Ok(None);
    }
    // Find packed binary parameter.
    let mut packed_param: Option<(Reg, ClifVal, usize)> = None;
    for (&param, &arg) in leaf.parameters.iter().zip(args) {
        if leaf.kinds[param.0] == ValueShape::Binary {
            let Some(&(packed, byte_len)) = caller_packed_bins.get(&arg) else {
                return Ok(None);
            };
            if packed_param.is_some() || !(1..=8).contains(&byte_len) {
                return Ok(None);
            }
            packed_param = Some((param, packed, byte_len));
        }
    }
    let Some((bin_param, packed_val, byte_len)) = packed_param else {
        return Ok(None);
    };

    // Inspect B1 phis: collect (dest, init_from_b0, next_from_b2).
    let mut phis: Vec<(Reg, Reg, Reg)> = Vec::new();
    let mut bin_regs: std::collections::HashSet<Reg> = std::collections::HashSet::new();
    bin_regs.insert(bin_param);
    let mut len_regs: std::collections::HashSet<Reg> = std::collections::HashSet::new();
    let mut b0_consts: HashMap<Reg, u64> = HashMap::new();
    for op in &b0.operations {
        match op {
            Op::Const { dest, value: celc_mir::sum_layout::Value::U64(v) } => {
                b0_consts.insert(*dest, *v);
            }
            Op::Len { dest, source } if bin_regs.contains(source) => {
                len_regs.insert(*dest);
            }
            _ => {}
        }
    }
    for op in &b1.operations {
        if let Op::Phi { dest, sources } = op {
            let mut from0 = None;
            let mut from2 = None;
            for &(pred, s) in sources {
                if pred.0 == 0 { from0 = Some(s); }
                else if pred.0 == 2 { from2 = Some(s); }
                else { return Ok(None); }
            }
            let (Some(s0), Some(s2)) = (from0, from2) else { return Ok(None); };
            if leaf.kinds[dest.0] == ValueShape::Binary {
                if s0 == bin_param && s2 == *dest {
                    bin_regs.insert(*dest);
                } else {
                    return Ok(None);
                }
            }
            phis.push((*dest, s0, s2));
        }
    }
    // Verify B1 exit condition is `idx_phi < len(bin)` where idx starts at 0 and increments by 1 in B2.
    let mut idx_phi: Option<Reg> = None;
    for op in &b1.operations {
        match op {
            Op::Phi { .. } => {}
            Op::Len { dest, source } if bin_regs.contains(source) => {
                len_regs.insert(*dest);
            }
            Op::Binary { dest, op: celc_mir::nested::Binary::Less, left, right }
                if *dest == condition && len_regs.contains(right) =>
            {
                idx_phi = Some(*left);
            }
            _ => return Ok(None),
        }
    }
    let Some(idx_reg) = idx_phi else { return Ok(None); };
    let Some(&(_, idx_init, idx_next)) = phis.iter().find(|&&(d, _, _)| d == idx_reg) else {
        return Ok(None);
    };
    if b0_consts.get(&idx_init) != Some(&0)
        || ret_reg == idx_reg
        || ret_reg == idx_next
        || bin_regs.contains(&ret_reg)
    {
        return Ok(None);
    }
    for op in &b0.operations {
        let allowed_len = matches!(op, Op::Len { source, .. } if bin_regs.contains(source));
        if !allowed_len && celc_mir::nested::operand_iter(op).any(|r| bin_regs.contains(&r)) {
            return Ok(None);
        }
    }
    // Verify B2 increments idx_reg by constant 1 and only calls single-block inline_scalar_leaf.
    let mut b2_consts: HashMap<Reg, u64> = HashMap::new();
    let mut idx_step_ok = false;
    let mut sub_calls: Vec<&Function> = Vec::new();
    for op in &b2.operations {
        let allowed_idx = matches!(op, Op::Index { source, index, .. } if bin_regs.contains(source) && *index == idx_reg);
        if !allowed_idx && celc_mir::nested::operand_iter(op).any(|r| bin_regs.contains(&r)) {
            return Ok(None);
        }
        match op {
            Op::Const { dest, value: celc_mir::sum_layout::Value::U64(v) } => {
                b2_consts.insert(*dest, *v);
            }
            Op::Binary { dest, op: celc_mir::nested::Binary::Add, left, right } if *dest == idx_next => {
                if (*left == idx_reg && b2_consts.get(right) == Some(&1))
                    || (*right == idx_reg && b2_consts.get(left) == Some(&1))
                {
                    idx_step_ok = true;
                }
            }
            Op::Call { name, .. } => {
                let Some(callee) = functions.get(name.as_str()) else { return Ok(None); };
                if callee.blocks.len() != 1 || !inline_scalar_leaf(callee) {
                    return Ok(None);
                }
                sub_calls.push(callee);
            }
            _ => {}
        }
    }
    if !idx_step_ok {
        return Ok(None);
    }

    // Compute exact total fuel: entry + byte_len * (header + sum(sub_call entry costs)).
    let schedule = crate::jit_fuel::Schedule::new(leaf, crate::jit_fuel::ordinary(leaf));
    let mut per_iter_cost = schedule.costs[1];
    let mut max_sub_bytes = 0usize;
    for &callee in &sub_calls {
        let sub_sched = crate::jit_fuel::Schedule::new(callee, crate::jit_fuel::ordinary(callee));
        per_iter_cost = per_iter_cost.saturating_add(sub_sched.costs[0]);
        max_sub_bytes = max_sub_bytes.max(super::logical_frame_bytes(callee));
    }
    let total_cost = schedule.costs[0].saturating_add(per_iter_cost.saturating_mul(byte_len as u64));
    charge_block(builder, ctx, total_cost, helpers.safepoint, fault);

    // Admit sub-call frame once before the unrolled iterations.
    if !sub_calls.is_empty() {
        let sub_depth = builder.ins().iadd_imm(caller_depth, -1);
        let underflow = builder.ins().icmp_imm(IntCC::SignedLessThan, sub_depth, 0);
        super::ops::trap_if(builder, underflow, fault, super::FAULT_DEPTH);
        let live = builder.ins().load(types::I64, MemFlags::trusted(), ctx, super::OFF_LIVE_BYTES);
        let limit = builder.ins().load(types::I64, MemFlags::trusted(), ctx, super::OFF_MEMORY_LIMIT);
        let combined = super::logical_frame_bytes(leaf).saturating_add(max_sub_bytes);
        let total = builder.ins().iadd_imm(live, combined as i64);
        let oom = builder.ins().icmp(IntCC::UnsignedGreaterThan, total, limit);
        super::ops::trap_if(builder, oom, fault, super::FAULT_MEMORY);
        record_memory_peak(builder, ctx, total);
    }

    // Emit B0.
    for op in &b0.operations {
        match op {
            Op::Len { dest, source } if bin_regs.contains(source) => {
                values[dest.0] = vec![builder.ins().iconst(types::I64, byte_len as i64)];
                constants[dest.0] = Some(byte_len as u64);
            }
            _ => {
                if let Op::Const { dest, value } = op {
                    constants[dest.0] = match value {
                        celc_mir::sum_layout::Value::U64(n) => Some(*n),
                        celc_mir::sum_layout::Value::I64(n) => Some(*n as u64),
                        _ => None,
                    };
                }
                lower_op(builder, leaf, op, values, constants, ctx, fault, helpers, false, texts, const_bytes, shapes, Default::default())?;
            }
        }
    }

    // Initialize B1 phis from B0.
    for &(dest, s0, _) in &phis {
        if !bin_regs.contains(&dest) {
            values[dest.0] = values[s0.0].clone();
            constants[dest.0] = constants[s0.0];
        }
    }

    // Unroll B2 for iter in 0..byte_len.
    for iter in 0..byte_len {
        values[idx_reg.0] = vec![builder.ins().iconst(types::I64, iter as i64)];
        constants[idx_reg.0] = Some(iter as u64);
        for op in &b2.operations {
            match op {
                Op::Index { dest, source, index } if bin_regs.contains(source) && *index == idx_reg => {
                    let shifted = if iter == 0 {
                        packed_val
                    } else {
                        builder.ins().ushr_imm(packed_val, (iter * 8) as i64)
                    };
                    let byte_val = builder.ins().band_imm(shifted, 0xff);
                    values[dest.0] = vec![byte_val];
                    constants[dest.0] = None;
                }
                Op::Call { dest, name, args: call_args } => {
                    let callee = functions[name.as_str()];
                    let mut sub_vals: Vec<Vec<ClifVal>> = vec![Vec::new(); callee.kinds.len()];
                    let mut sub_consts: Vec<Option<u64>> = vec![None; callee.kinds.len()];
                    for (&p, &a) in callee.parameters.iter().zip(call_args) {
                        sub_vals[p.0] = values[a.0].clone();
                        sub_consts[p.0] = constants[a.0];
                    }
                    let sub_safe = super::branches::checked_u64_range_ops_with_args(callee, None, None, None).0;
                    let sub_blk = &callee.blocks[0];
                    for sop in &sub_blk.operations {
                        if let Op::Const { dest: sd, value } = sop {
                            sub_consts[sd.0] = match value {
                                celc_mir::sum_layout::Value::U64(n) => Some(*n),
                                celc_mir::sum_layout::Value::I64(n) => Some(*n as u64),
                                _ => None,
                            };
                        } else if let Op::Clone { dest: sd, source: ss } = sop {
                            sub_consts[sd.0] = sub_consts[ss.0];
                        }
                        if let Op::Binary { dest: sd, op: bop, left, right } = sop {
                            if sub_safe.contains(sd) {
                                let a = sub_vals[left.0][0];
                                let b = sub_vals[right.0][0];
                                let v = match bop {
                                    celc_mir::nested::Binary::Add => builder.ins().iadd(a, b),
                                    celc_mir::nested::Binary::Subtract => builder.ins().isub(a, b),
                                    celc_mir::nested::Binary::Multiply => builder.ins().imul(a, b),
                                    celc_mir::nested::Binary::Divide | celc_mir::nested::Binary::Remainder => {
                                        super::ops::lower_unchecked_u64_div_rem(builder, *bop, a, b, sub_consts[right.0])
                                    }
                                    celc_mir::nested::Binary::Bits(celc_parser::bitwise::Bitwise::Left) => builder.ins().ishl(a, b),
                                    celc_mir::nested::Binary::Bits(celc_parser::bitwise::Bitwise::Right) => builder.ins().ushr(a, b),
                                    _ => unreachable!(),
                                };
                                sub_vals[sd.0] = vec![v];
                                continue;
                            }
                        }
                        lower_op(builder, callee, sop, &mut sub_vals, &sub_consts, ctx, fault, helpers, false, texts, const_bytes, shapes, Default::default())?;
                    }
                    let Some(Exit::Return(sret)) = sub_blk.exit else { unreachable!() };
                    values[dest.0] = sub_vals[sret.0].clone();
                    constants[dest.0] = None;
                }
                Op::Binary { dest, .. } if *dest == idx_next => {
                    // Induction variable increment is handled by compile-time unroll index.
                }
                Op::Binary { dest, op: bin_op, left, right } if leaf_safe_ops.contains(dest) => {
                    let a = values[left.0][0];
                    let b = values[right.0][0];
                    let v = match bin_op {
                        celc_mir::nested::Binary::Add => builder.ins().iadd(a, b),
                        celc_mir::nested::Binary::Subtract => builder.ins().isub(a, b),
                        celc_mir::nested::Binary::Multiply => builder.ins().imul(a, b),
                        celc_mir::nested::Binary::Divide | celc_mir::nested::Binary::Remainder => {
                            super::ops::lower_unchecked_u64_div_rem(builder, *bin_op, a, b, constants[right.0])
                        }
                        celc_mir::nested::Binary::Bits(celc_parser::bitwise::Bitwise::Left) => builder.ins().ishl(a, b),
                        celc_mir::nested::Binary::Bits(celc_parser::bitwise::Bitwise::Right) => builder.ins().ushr(a, b),
                        _ => unreachable!(),
                    };
                    values[dest.0] = vec![v];
                }
                _ => {
                    lower_op(builder, leaf, op, values, constants, ctx, fault, helpers, false, texts, const_bytes, shapes, Default::default())?;
                }
            }
        }
        // Update loop-carried phis from B2 back-edge.
        let updates: Vec<(Reg, Vec<ClifVal>)> = phis
            .iter()
            .filter(|&&(d, _, _)| d != idx_reg && !bin_regs.contains(&d))
            .map(|&(d, _, s2)| (d, values[s2.0].clone()))
            .collect();
        for (d, vals) in updates {
            values[d.0] = vals;
            constants[d.0] = None;
        }
    }

    Ok(Some(values[ret_reg.0].clone()))
}

fn emit_inline_leaf(builder: &mut FunctionBuilder, leaf: &Function, args: &[Reg],
    caller_regs: &[Vec<ClifVal>], caller_constants: &[Option<u64>],
    caller_ranges: &super::branches::U64RangeInfo,
    caller_bin_hdrs: &HashMap<Reg, (ClifVal, ClifVal)>,
    caller_packed_bins: &HashMap<Reg, (ClifVal, usize)>,
    functions: &HashMap<&str, &Function>,
    caller_depth: ClifVal,
    next_inline_var: &mut u32,
    ephemeral_packed_out: Option<&mut Option<(ClifVal, usize)>>,
    ctx: ClifVal, fault: Block,
    helpers: &mut RuntimeHelperRefs<'_>, host_calls: &mut super::host_call::Calls,
    texts: &mut Vec<String>, const_bytes: &mut Vec<std::sync::Arc<[u8]>>, shapes: &mut Vec<ValueShape>,
) -> Result<Vec<ClifVal>, String> {
    let mut values = vec![Vec::new(); leaf.kinds.len()];
    let mut constants = vec![None; leaf.kinds.len()];
    for (param, arg) in leaf.parameters.iter().zip(args) {
        values[param.0] = caller_regs[arg.0].clone();
        constants[param.0] = caller_constants[arg.0];
    }
    let arg_ranges: Vec<Option<(u64, u64)>> = args
        .iter()
        .map(|a| caller_ranges.regs.get(a.0).copied().flatten())
        .collect();
    let mut arg_field_ranges: HashMap<(usize, usize), (u64, u64)> = HashMap::new();
    for (pi, arg) in args.iter().enumerate() {
        if let ValueShape::Struct { fields, .. } = &leaf.kinds[leaf.parameters[pi].0] {
            for fi in 0..fields.len() {
                if let Some(&rng) = caller_ranges.record_fields.get(&(*arg, fi)) {
                    arg_field_ranges.insert((pi, fi), rng);
                }
            }
        }
    }
    let (leaf_safe_ops, leaf_range_info) = super::branches::checked_u64_range_ops_with_args(
        leaf,
        Some(&arg_ranges),
        (!arg_field_ranges.is_empty()).then_some(&arg_field_ranges),
        None,
    );
    if let Some(res) = try_emit_branchless_scalar_leaf(
        builder, leaf, &mut values, &mut constants, &leaf_safe_ops, ctx, fault, helpers, texts, const_bytes, shapes,
    )? {
        return Ok(res);
    }
    if let Some(res) = try_emit_branchless_packed_match_leaf(
        builder, leaf, args, &mut values, &mut constants, &leaf_safe_ops, caller_packed_bins, ctx, fault, helpers,
    )? {
        return Ok(res);
    }
    if inline_binary_constructor_leaf(leaf) {
        let schedule = crate::jit_fuel::Schedule::new(leaf, crate::jit_fuel::ordinary(leaf));
        charge_block(builder, ctx, schedule.costs[0], helpers.safepoint, fault);
        let blk = &leaf.blocks[0];
        let mut bin_bytes: HashMap<Reg, Vec<ClifVal>> = HashMap::new();
        for op in &blk.operations {
            match op {
                Op::Const { dest, value: celc_mir::sum_layout::Value::Bytes(bytes) } => {
                    let vals = bytes
                        .iter()
                        .map(|&b| builder.ins().iconst(types::I64, i64::from(b)))
                        .collect();
                    bin_bytes.insert(*dest, vals);
                }
                Op::BinaryNew { dest } => {
                    bin_bytes.insert(*dest, Vec::new());
                }
                Op::BinaryPush { dest, source, value } => {
                    let mut v = bin_bytes.get(source).cloned().unwrap_or_default();
                    v.push(values[value.0][0]);
                    bin_bytes.insert(*dest, v);
                }
                Op::BinaryConcat { dest, left, right } => {
                    let mut v = bin_bytes.get(left).cloned().unwrap_or_default();
                    if let Some(rb) = bin_bytes.get(right) {
                        v.extend_from_slice(rb);
                    }
                    bin_bytes.insert(*dest, v);
                }
                Op::Clone { dest, source } if leaf.kinds[source.0] == ValueShape::Binary => {
                    if let Some(v) = bin_bytes.get(source).cloned() {
                        bin_bytes.insert(*dest, v);
                    }
                }
                _ => {
                    if let Op::Const { dest, value } = op {
                        match value {
                            celc_mir::sum_layout::Value::U64(v) => constants[dest.0] = Some(*v),
                            celc_mir::sum_layout::Value::I64(v) => constants[dest.0] = Some(*v as u64),
                            celc_mir::sum_layout::Value::Bool(b) => constants[dest.0] = Some(u64::from(*b)),
                            _ => {}
                        }
                    } else if let Op::Clone { dest, source } = op {
                        constants[dest.0] = constants[source.0];
                    }
                    if let Op::Binary { dest, op: bin_op, left, right } = op {
                        if leaf_safe_ops.contains(dest) {
                            let a = values[left.0][0];
                            let b = values[right.0][0];
                            let val = match bin_op {
                                celc_mir::nested::Binary::Add => builder.ins().iadd(a, b),
                                celc_mir::nested::Binary::Subtract => builder.ins().isub(a, b),
                                celc_mir::nested::Binary::Multiply => builder.ins().imul(a, b),
                                celc_mir::nested::Binary::Divide | celc_mir::nested::Binary::Remainder => {
                                    super::ops::lower_unchecked_u64_div_rem(builder, *bin_op, a, b, constants[right.0])
                                }
                                celc_mir::nested::Binary::Bits(celc_parser::bitwise::Bitwise::Left) => builder.ins().ishl(a, b),
                                celc_mir::nested::Binary::Bits(celc_parser::bitwise::Bitwise::Right) => builder.ins().ushr(a, b),
                                _ => unreachable!(),
                            };
                            values[dest.0] = vec![val];
                            continue;
                        }
                    }
                    lower_op(
                        builder, leaf, op, &mut values, &constants,
                        ctx, fault, helpers, false, texts, const_bytes, shapes, Default::default(),
                    )?;
                }
            }
        }
        let Some(Exit::Return(ret)) = blk.exit else { unreachable!() };
        let bytes = bin_bytes.get(&ret).expect("verified binary constructor leaf");
        let mut packed = builder.ins().band_imm(bytes[0], 0xff);
        let mut or_all = bytes[0];
        for (idx, &b) in bytes.iter().enumerate().skip(1) {
            or_all = builder.ins().bor(or_all, b);
            let masked = builder.ins().band_imm(b, 0xff);
            let shifted = builder.ins().ishl_imm(masked, (idx * 8) as i64);
            packed = builder.ins().bor(packed, shifted);
        }
        let bad = builder.ins().icmp_imm(IntCC::UnsignedGreaterThan, or_all, 255);
        if let Some(slot) = ephemeral_packed_out {
            super::ops::trap_if(builder, bad, fault, super::FAULT_INVALID_VALUE);
            *slot = Some((packed, bytes.len()));
            return Ok(vec![packed]);
        }
        let bad_bit = builder.ins().ishl_imm(bad, 7);
        let len_const = builder.ins().iconst(types::I8, bytes.len() as i64);
        let len_and_bad = builder.ins().bor(len_const, bad_bit);
        let call = helpers.call_binary_from_u64(builder, &[ctx, packed, len_and_bad]);
        let h = builder.inst_results(call)[0];
        super::ops::check_ctx_fault(builder, ctx, fault);
        return Ok(vec![h]);
    }
    if let Some(res) = try_emit_unrolled_packed_binary_loop(
        builder, leaf, args, &mut values, &mut constants, &leaf_safe_ops, caller_packed_bins, functions,
        caller_depth, ctx, fault, helpers, texts, const_bytes, shapes,
    )? {
        return Ok(res);
    }
    let done = builder.create_block();
    let result = ShapeLayout::of(leaf.signature.result.as_ref().unwrap()).ok_or("unsupported inline result")?;
    for ty in result.slots { builder.append_block_param(done, ty); }
    let blocks: Vec<_> = (0..leaf.blocks.len()).map(|_| builder.create_block()).collect();
    let mut leaf_phis: Vec<Vec<(Reg, usize, Vec<(celc_mir::nested::Block, Reg)>)>> = vec![Vec::new(); leaf.blocks.len()];
    for (b_idx, blk) in leaf.blocks.iter().enumerate() {
        for op in &blk.operations {
            if let Op::Phi { dest, sources } = op {
                let layout = ShapeLayout::of(&leaf.kinds[dest.0]).ok_or("unsupported inline phi")?;
                let n_slots = layout.slots.len();
                for ty in layout.slots {
                    builder.append_block_param(blocks[b_idx], ty);
                }
                leaf_phis[b_idx].push((*dest, n_slots, sources.clone()));
            }
        }
    }
    let edge_args = |target: usize, pred: usize, values: &[Vec<ClifVal>]| -> Vec<ClifVal> {
        let mut out = Vec::new();
        for (_, _, sources) in &leaf_phis[target] {
            if let Some(&(_, src_reg)) = sources.iter().find(|&&(p, _)| p.0 == pred) {
                out.extend_from_slice(&values[src_reg.0]);
            }
        }
        out
    };
    let mut param_bin_hdrs: HashMap<Reg, (ClifVal, ClifVal)> = HashMap::new();
    let mut param_packed_bins: HashMap<Reg, (ClifVal, usize)> = HashMap::new();
    let mut ephemeral_slices: HashMap<Reg, (ClifVal, ClifVal)> = HashMap::new();
    let mut ephemeral_packed_slices: HashMap<Reg, (ClifVal, ClifVal)> = HashMap::new();
    // Propagate `when sub_len_reg == const_K` guards to single-pred branch targets so
    // `body[0..K]` inside `<<..., body:length/binary>> when length == K -> ...` skips redundant bounds traps.
    let mut slice_len_reg: HashMap<Reg, Reg> = HashMap::new();
    let mut leaf_const_u64: HashMap<Reg, u64> = HashMap::new();
    let mut block_proven_slice_len: Vec<HashMap<Reg, u64>> = vec![HashMap::new(); leaf.blocks.len()];
    {
        let mut pred_cnt = vec![0usize; leaf.blocks.len()];
        for blk in &leaf.blocks {
            match blk.exit {
                Some(Exit::Jump(t)) => pred_cnt[t.0] += 1,
                Some(Exit::Branch { yes, no, .. }) => { pred_cnt[yes.0] += 1; pred_cnt[no.0] += 1; }
                _ => {}
            }
        }
        let mut add_const_reg: HashMap<Reg, (Reg, u64)> = HashMap::new();
        let mut eq_const_reg: HashMap<Reg, (Reg, u64)> = HashMap::new();
        for (bi, blk) in leaf.blocks.iter().enumerate() {
            for op in &blk.operations {
                match op {
                    Op::Const { dest, value: celc_mir::sum_layout::Value::U64(v) } => {
                        leaf_const_u64.insert(*dest, *v);
                    }
                    Op::Binary { dest, op: celc_mir::nested::Binary::Add, left, right } => {
                        if let Some(&c) = leaf_const_u64.get(left) {
                            add_const_reg.insert(*dest, (*right, c));
                        } else if let Some(&c) = leaf_const_u64.get(right) {
                            add_const_reg.insert(*dest, (*left, c));
                        }
                    }
                    Op::Slice { dest, start, end, .. } => {
                        if let (Some(&s_c), Some(&(var_r, add_c))) = (leaf_const_u64.get(start), add_const_reg.get(end)) {
                            if s_c == add_c {
                                slice_len_reg.insert(*dest, var_r);
                            }
                        } else if leaf_const_u64.get(start) == Some(&0) {
                            slice_len_reg.insert(*dest, *end);
                        }
                    }
                    Op::Equal { dest, left, right } if leaf.kinds[left.0] == ValueShape::U64 => {
                        if let Some(&c) = leaf_const_u64.get(right) {
                            eq_const_reg.insert(*dest, (*left, c));
                        } else if let Some(&c) = leaf_const_u64.get(left) {
                            eq_const_reg.insert(*dest, (*right, c));
                        }
                    }
                    _ => {}
                }
            }
            let cur_proven = block_proven_slice_len[bi].clone();
            match blk.exit {
                Some(Exit::Jump(t)) if pred_cnt[t.0] == 1 => {
                    block_proven_slice_len[t.0] = cur_proven;
                }
                Some(Exit::Branch { condition, yes, no }) => {
                    if pred_cnt[no.0] == 1 {
                        block_proven_slice_len[no.0] = cur_proven.clone();
                    }
                    if pred_cnt[yes.0] == 1 {
                        let mut yp = cur_proven;
                        if let Some(&(lreg, k_val)) = eq_const_reg.get(&condition) {
                            for (&sl_reg, &sl_lreg) in &slice_len_reg {
                                if sl_lreg == lreg {
                                    yp.insert(sl_reg, k_val);
                                }
                            }
                        }
                        block_proven_slice_len[yes.0] = yp;
                    }
                }
                _ => {}
            }
        }
    }
    let has_nested_scalar_call = leaf.blocks.iter().flat_map(|b| &b.operations).any(|op| {
        matches!(op, Op::Call { name, .. } if name != &leaf.name && functions.get(name.as_str()).is_some_and(|c| inline_scalar_leaf(c)))
    });
    let sub_admitted_var = has_nested_scalar_call.then(|| {
        let v = Variable::from_u32(*next_inline_var);
        *next_inline_var += 1;
        builder.declare_var(v, types::I64);
        v
    });
    let mut sub_depth_val: Option<ClifVal> = None;
    let single = blocks.len() == 1;
    if !single { builder.ins().jump(blocks[0], &[]); }
    let leaf_guarded = celc_mir::vector_liveness::guarded_indices(leaf);
    let (leaf_u16_skip, leaf_u16_loads) = find_guarded_binary_u16_le_loads(leaf, &leaf_guarded);
    let schedule = crate::jit_fuel::Schedule::new(leaf, crate::jit_fuel::ordinary(leaf));
    for i in schedule.order {
        if !single {
            builder.switch_to_block(blocks[i]);
            if !leaf_phis[i].is_empty() {
                let params: Vec<ClifVal> = builder.block_params(blocks[i]).to_vec();
                let mut off = 0usize;
                for &(dest, n_slots, _) in &leaf_phis[i] {
                    values[dest.0] = params[off..off + n_slots].to_vec();
                    off += n_slots;
                }
            }
        }
        let body = &leaf.blocks[i];
        if i == 0 || schedule.headers[i] {
            charge_block(builder, ctx, schedule.costs[i], helpers.safepoint, fault);
        }
        if i == 0 {
            if let Some(var) = sub_admitted_var {
                let zero = builder.ins().iconst(types::I64, 0);
                builder.def_var(var, zero);
                sub_depth_val = Some(builder.ins().iadd_imm(caller_depth, -1));
            }
            for (&param, &arg) in leaf.parameters.iter().zip(args) {
                if leaf.kinds[param.0] == ValueShape::Binary {
                    if let Some(&packed_info) = caller_packed_bins.get(&arg) {
                        param_packed_bins.insert(param, packed_info);
                    } else if let Some(&pair) = caller_bin_hdrs.get(&arg) {
                        param_bin_hdrs.insert(param, pair);
                    } else {
                        let hdr = super::ops::sequence_header(builder, ctx, values[param.0][0], super::OFF_BINARY_HEADERS_PTR);
                        let pty = builder.func.dfg.value_type(ctx);
                        let p = builder.ins().load(pty, MemFlags::trusted(), hdr, 0);
                        let l = builder.ins().load(types::I64, MemFlags::trusted(), hdr, 8);
                        param_bin_hdrs.insert(param, (p, l));
                    }
                }
            }
            for blk in &leaf.blocks {
                for op in &blk.operations {
                    if let Op::Phi { dest, sources } = op {
                        if leaf.kinds[dest.0] == ValueShape::Binary {
                            let mut non_self = sources.iter().map(|&(_, s)| s).filter(|&s| s != *dest);
                            if let Some(root) = non_self.next() {
                                if non_self.all(|s| s == root) {
                                    if let Some(&packed_info) = param_packed_bins.get(&root) {
                                        param_packed_bins.insert(*dest, packed_info);
                                    } else if let Some(&pair) = param_bin_hdrs.get(&root) {
                                        param_bin_hdrs.insert(*dest, pair);
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        let mut block_bin_hdrs: HashMap<Reg, (ClifVal, ClifVal)> = HashMap::new();
        for op in &body.operations {
            if matches!(op, Op::Phi { .. }) {
                continue;
            }
            if !leaf_u16_skip.is_empty() {
                if let Some(d) = celc_mir::nested::defined_register_iter(op).next() {
                    if leaf_u16_skip.contains(&d) {
                        continue;
                    }
                    if let Some(&(bin, k_lo)) = leaf_u16_loads.get(&d) {
                        if let Some(&(packed, _)) = param_packed_bins.get(&bin) {
                            let shifted = if k_lo == 0 {
                                packed
                            } else {
                                builder.ins().ushr_imm(packed, (k_lo * 8) as i64)
                            };
                            let val = builder.ins().band_imm(shifted, 0xffff);
                            values[d.0] = vec![val];
                            continue;
                        }
                        let (ptr, _) = ephemeral_slices
                            .get(&bin)
                            .or_else(|| param_bin_hdrs.get(&bin))
                            .or_else(|| block_bin_hdrs.get(&bin))
                            .copied()
                            .unwrap_or_else(|| {
                                let hdr = super::ops::sequence_header(builder, ctx, values[bin.0][0], super::OFF_BINARY_HEADERS_PTR);
                                let pty = builder.func.dfg.value_type(ctx);
                                let p = builder.ins().load(pty, MemFlags::trusted(), hdr, 0);
                                let l = builder.ins().load(types::I64, MemFlags::trusted(), hdr, 8);
                                block_bin_hdrs.insert(bin, (p, l));
                                (p, l)
                            });
                        let val = builder.ins().uload16(types::I64, MemFlags::trusted(), ptr, k_lo as i32);
                        values[d.0] = vec![val];
                        continue;
                    }
                }
            }
            if let Op::Binary { dest, op: bin_op, left, right } = op {
                if leaf.kinds[dest.0] == ValueShape::U64
                    && matches!(bin_op, celc_mir::nested::Binary::Remainder | celc_mir::nested::Binary::Divide)
                {
                    if let (Some((_, l_hi)), Some(d)) = (
                        leaf_range_info.regs.get(left.0).copied().flatten(),
                        constants.get(right.0).copied().flatten(),
                    ) {
                        if d > l_hi {
                            if *bin_op == celc_mir::nested::Binary::Remainder {
                                values[dest.0] = vec![values[left.0][0]];
                                constants[dest.0] = constants[left.0];
                            } else {
                                values[dest.0] = vec![builder.ins().iconst(types::I64, 0)];
                                constants[dest.0] = Some(0);
                            }
                            continue;
                        }
                    }
                }
                if leaf_safe_ops.contains(dest) {
                    let a = values[left.0][0];
                    let b = values[right.0][0];
                    let val = match bin_op {
                        celc_mir::nested::Binary::Add => builder.ins().iadd(a, b),
                        celc_mir::nested::Binary::Subtract => builder.ins().isub(a, b),
                        celc_mir::nested::Binary::Multiply => builder.ins().imul(a, b),
                        celc_mir::nested::Binary::Divide | celc_mir::nested::Binary::Remainder => {
                            super::ops::lower_unchecked_u64_div_rem(builder, *bin_op, a, b, constants[right.0])
                        }
                        celc_mir::nested::Binary::Bits(celc_parser::bitwise::Bitwise::Left) => builder.ins().ishl(a, b),
                        celc_mir::nested::Binary::Bits(celc_parser::bitwise::Bitwise::Right) => builder.ins().ushr(a, b),
                        _ => unreachable!("leaf_safe_ops only admits proven-safe integer ops"),
                    };
                    values[dest.0] = vec![val];
                    continue;
                }
            }
            if let Op::Slice { dest, source, start, end } = op {
                if leaf.kinds[source.0] == ValueShape::Binary && leaf.kinds[dest.0] == ValueShape::Binary {
                    let packed_src = param_packed_bins
                        .get(source)
                        .map(|&(p, l)| (p, builder.ins().iconst(types::I64, l as i64)))
                        .or_else(|| ephemeral_packed_slices.get(source).copied());
                    if let Some((packed, src_len)) = packed_src {
                        let s_val = values[start.0][0];
                        let e_val = values[end.0][0];
                        if matches!(leaf.kinds[start.0], ValueShape::I64) {
                            let neg = builder.ins().icmp_imm(IntCC::SignedLessThan, s_val, 0);
                            super::ops::trap_if(builder, neg, fault, super::FAULT_BOUNDS);
                        }
                        if matches!(leaf.kinds[end.0], ValueShape::I64) {
                            let neg = builder.ins().icmp_imm(IntCC::SignedLessThan, e_val, 0);
                            super::ops::trap_if(builder, neg, fault, super::FAULT_BOUNDS);
                        }
                        let bad_order = builder.ins().icmp(IntCC::UnsignedGreaterThan, s_val, e_val);
                        let bad_end = builder.ins().icmp(IntCC::UnsignedGreaterThan, e_val, src_len);
                        let bad = builder.ins().bor(bad_order, bad_end);
                        super::ops::trap_if(builder, bad, fault, super::FAULT_BOUNDS);
                        let sub_len = builder.ins().isub(e_val, s_val);
                        let shift = builder.ins().ishl_imm(s_val, 3);
                        let sub_packed = builder.ins().ushr(packed, shift);
                        ephemeral_packed_slices.insert(*dest, (sub_packed, sub_len));
                        continue;
                    }
                    let (src_ptr, src_len) = ephemeral_slices
                        .get(source)
                        .or_else(|| param_bin_hdrs.get(source))
                        .or_else(|| block_bin_hdrs.get(source))
                        .copied()
                        .unwrap_or_else(|| {
                            let hdr = super::ops::sequence_header(builder, ctx, values[source.0][0], super::OFF_BINARY_HEADERS_PTR);
                            let pty = builder.func.dfg.value_type(ctx);
                            let p = builder.ins().load(pty, MemFlags::trusted(), hdr, 0);
                            let l = builder.ins().load(types::I64, MemFlags::trusted(), hdr, 8);
                            block_bin_hdrs.insert(*source, (p, l));
                            (p, l)
                        });
                    let s_val = values[start.0][0];
                    let e_val = values[end.0][0];
                    if matches!(leaf.kinds[start.0], ValueShape::I64) {
                        let neg = builder.ins().icmp_imm(IntCC::SignedLessThan, s_val, 0);
                        super::ops::trap_if(builder, neg, fault, super::FAULT_BOUNDS);
                    }
                    if matches!(leaf.kinds[end.0], ValueShape::I64) {
                        let neg = builder.ins().icmp_imm(IntCC::SignedLessThan, e_val, 0);
                        super::ops::trap_if(builder, neg, fault, super::FAULT_BOUNDS);
                    }
                    let bad_order = builder.ins().icmp(IntCC::UnsignedGreaterThan, s_val, e_val);
                    let bad_end = builder.ins().icmp(IntCC::UnsignedGreaterThan, e_val, src_len);
                    let bad = builder.ins().bor(bad_order, bad_end);
                    super::ops::trap_if(builder, bad, fault, super::FAULT_BOUNDS);
                    let sub_len = builder.ins().isub(e_val, s_val);
                    let sub_ptr = builder.ins().iadd(src_ptr, s_val);
                    ephemeral_slices.insert(*dest, (sub_ptr, sub_len));
                    continue;
                }
            }
            if let Op::Len { dest, source } = op {
                if leaf.kinds[source.0] == ValueShape::Binary {
                    if let Some(&(_, byte_len)) = param_packed_bins.get(source) {
                        values[dest.0] = vec![builder.ins().iconst(types::I64, byte_len as i64)];
                        constants[dest.0] = Some(byte_len as u64);
                        continue;
                    }
                    if let Some(&(_, sub_len)) = ephemeral_packed_slices.get(source) {
                        values[dest.0] = vec![sub_len];
                        continue;
                    }
                    let (_, l) = ephemeral_slices
                        .get(source)
                        .or_else(|| param_bin_hdrs.get(source))
                        .or_else(|| block_bin_hdrs.get(source))
                        .copied()
                        .unwrap_or_else(|| {
                            let hdr = super::ops::sequence_header(builder, ctx, values[source.0][0], super::OFF_BINARY_HEADERS_PTR);
                            let pty = builder.func.dfg.value_type(ctx);
                            let p = builder.ins().load(pty, MemFlags::trusted(), hdr, 0);
                            let l = builder.ins().load(types::I64, MemFlags::trusted(), hdr, 8);
                            block_bin_hdrs.insert(*source, (p, l));
                            (p, l)
                        });
                    values[dest.0] = vec![l];
                    continue;
                }
            }
            if let Op::Call { dest, name, args: call_args } = op {
                if name != &leaf.name {
                    if let Some(&sub_leaf) = functions.get(name.as_str()).filter(|c| inline_scalar_leaf(c)) {
                        if let (Some(var), Some(s_depth)) = (sub_admitted_var, sub_depth_val) {
                            let combined = (super::logical_frame_bytes(leaf) + super::logical_frame_bytes(sub_leaf)).max(1) as i64;
                            let credit = builder.use_var(var);
                            let enough = builder.ins().icmp_imm(IntCC::UnsignedGreaterThanOrEqual, credit, combined);
                            let check_blk = builder.create_block();
                            let ready_blk = builder.create_block();
                            builder.set_cold_block(check_blk);
                            builder.ins().brif(enough, ready_blk, &[], check_blk, &[]);
                            builder.switch_to_block(check_blk);
                            enter_frame(builder, ctx, s_depth, fault, false);
                            let ty = builder.func.dfg.value_type(ctx);
                            let live = builder.ins().load(ty, MemFlags::trusted(), ctx, super::OFF_LIVE_BYTES);
                            let limit = builder.ins().load(ty, MemFlags::trusted(), ctx, super::OFF_MEMORY_LIMIT);
                            let avail = builder.ins().isub(limit, live);
                            let exceeded = builder.ins().icmp_imm(IntCC::UnsignedLessThan, avail, combined);
                            super::ops::trap_if(builder, exceeded, fault, super::FAULT_MEMORY);
                            let total = builder.ins().iadd_imm(live, combined);
                            record_memory_peak(builder, ctx, total);
                            let new_credit = builder.ins().iconst(types::I64, combined);
                            builder.def_var(var, new_credit);
                            builder.ins().jump(ready_blk, &[]);
                            builder.switch_to_block(ready_blk);
                        }
                        values[dest.0] = emit_inline_leaf(
                            builder, sub_leaf, call_args, &values, &constants, &leaf_range_info,
                            &param_bin_hdrs, &param_packed_bins, functions,
                            sub_depth_val.unwrap_or(caller_depth), next_inline_var, None,
                            ctx, fault, helpers, host_calls, texts, const_bytes, shapes,
                        )?;
                        continue;
                    }
                }
                let id = super::host_call::intern(host_calls, name, leaf, call_args, Some(*dest), 0)?;
                let layout = ShapeLayout::of(&leaf.kinds[dest.0]).ok_or("unsupported inline const table result")?;
                if let Some(spec) = super::host_call::inline_const_table_spec(host_calls, id) {
                    let res = emit_inline_const_table(builder, ctx, fault, helpers, id, spec, values[call_args[0].0][0], layout.slots[0]);
                    values[dest.0] = vec![res];
                    continue;
                }
                let raw_arg = values[call_args[0].0][0];
                let arg_ty = builder.func.dfg.value_type(raw_arg);
                let packed = pack_slot_to_i64(builder, raw_arg, arg_ty);
                store_slot(builder, ctx, OFF_ARG_SLOTS, 0, packed);
                let id_v = builder.ins().iconst(types::I32, i64::from(id));
                let call = helpers.call_host_call(builder, &[ctx, id_v]);
                let status = builder.inst_results(call)[0];
                let ok_blk = builder.create_block();
                builder.ins().brif(status, fault, &[status], ok_blk, &[]);
                builder.switch_to_block(ok_blk);
                let raw = load_slot(builder, ctx, OFF_RET_SLOTS, 0);
                values[dest.0] = vec![unpack_slot_from_i64(builder, raw, layout.slots[0])];
                continue;
            }
            if let Op::Const { dest, value } = op {
                constants[dest.0] = match value {
                    celc_mir::sum_layout::Value::U64(n) => Some(*n),
                    celc_mir::sum_layout::Value::I64(n) => Some(*n as u64),
                    _ => None,
                };
            } else if let Op::Clone { dest, source } = op {
                constants[dest.0] = constants[source.0];
            }
            if let Op::Index { dest, source, index } = op {
                if leaf.kinds[source.0] == ValueShape::Binary {
                    if let Some(&(packed, byte_len)) = param_packed_bins.get(source) {
                        let idx_val = values[index.0][0];
                        if !leaf_guarded.contains_key(dest) {
                            if matches!(leaf.kinds[index.0], ValueShape::I64) {
                                let neg = builder.ins().icmp_imm(IntCC::SignedLessThan, idx_val, 0);
                                super::ops::trap_if(builder, neg, fault, super::FAULT_BOUNDS);
                            }
                            let oob = builder.ins().icmp_imm(IntCC::UnsignedGreaterThanOrEqual, idx_val, byte_len as i64);
                            super::ops::trap_if(builder, oob, fault, super::FAULT_BOUNDS);
                        }
                        let shift = builder.ins().ishl_imm(idx_val, 3);
                        let shifted = builder.ins().ushr(packed, shift);
                        let byte = builder.ins().band_imm(shifted, 0xff);
                        values[dest.0] = vec![byte];
                        continue;
                    }
                    if let Some(&(packed, sub_len)) = ephemeral_packed_slices.get(source) {
                        let idx_val = values[index.0][0];
                        if !leaf_guarded.contains_key(dest) {
                            if matches!(leaf.kinds[index.0], ValueShape::I64) {
                                let neg = builder.ins().icmp_imm(IntCC::SignedLessThan, idx_val, 0);
                                super::ops::trap_if(builder, neg, fault, super::FAULT_BOUNDS);
                            }
                            let oob = builder.ins().icmp(IntCC::UnsignedGreaterThanOrEqual, idx_val, sub_len);
                            super::ops::trap_if(builder, oob, fault, super::FAULT_BOUNDS);
                        }
                        let shift = builder.ins().ishl_imm(idx_val, 3);
                        let shifted = builder.ins().ushr(packed, shift);
                        let byte = builder.ins().band_imm(shifted, 0xff);
                        values[dest.0] = vec![byte];
                        continue;
                    }
                }
            }
            let idx_read = if let Op::Index { dest, source, index } = op {
                let proven_by_guard = block_proven_slice_len[i]
                    .get(source)
                    .zip(constants[index.0])
                    .is_some_and(|(&slen, idx_c)| idx_c < slen);
                let guarded = leaf_guarded.contains_key(dest) || proven_by_guard;
                if leaf.kinds[source.0] == ValueShape::Binary {
                    let view = ephemeral_slices
                        .get(source)
                        .or_else(|| param_bin_hdrs.get(source))
                        .or_else(|| block_bin_hdrs.get(source))
                        .copied()
                        .unwrap_or_else(|| {
                            let hdr = super::ops::sequence_header(builder, ctx, values[source.0][0], super::OFF_BINARY_HEADERS_PTR);
                            let pty = builder.func.dfg.value_type(ctx);
                            let p = builder.ins().load(pty, MemFlags::trusted(), hdr, 0);
                            let l = builder.ins().load(types::I64, MemFlags::trusted(), hdr, 8);
                            block_bin_hdrs.insert(*source, (p, l));
                            (p, l)
                        });
                    super::ops::IndexRead { view: Some(view), guarded, ..Default::default() }
                } else {
                    super::ops::IndexRead { guarded, ..Default::default() }
                }
            } else {
                Default::default()
            };
            lower_op(builder, leaf, op, &mut values, &constants, ctx, fault, helpers, false, texts, const_bytes, shapes, idx_read)?;
        }
        match body.exit {
            Some(Exit::Return(r)) if single => return Ok(values[r.0].clone()),
            Some(Exit::Return(r)) => { builder.ins().jump(done, &values[r.0]); }
            Some(Exit::Jump(t)) => {
                let ea = edge_args(t.0, i, &values);
                builder.ins().jump(blocks[t.0], &ea);
            }
            Some(Exit::Branch { condition, yes, no }) => {
                let ya = edge_args(yes.0, i, &values);
                let na = edge_args(no.0, i, &values);
                builder.ins().brif(values[condition.0][0], blocks[yes.0], &ya, blocks[no.0], &na);
            }
            Some(Exit::Trap) => {
                let code = builder.ins().iconst(types::I8, i64::from(FAULT_TRAP));
                builder.ins().jump(fault, &[code]);
            }
            _ => return Err("invalid inline leaf exit".into()),
        }
    }
    builder.switch_to_block(done);
    Ok(builder.block_params(done).to_vec())
}


/// Detect a single non-escaping, non-recursive function-local `Op::VecNew`
/// in the entry block (capacity 0) that can safely reuse `ctx.scratch_vec_handle`.
fn find_local_scratch_vec(
    func: &Function,
    vector_plan: Option<&VectorPlan>,
) -> Option<(usize, usize, u32, i64, std::collections::HashSet<Reg>)> {
    if func.blocks.is_empty() {
        return None;
    }
    for block in &func.blocks {
        if block.fault_target.is_some_and(|ft| ft.0 == 0) {
            return None;
        }
        match block.exit {
            Some(Exit::Jump(t)) if t.0 == 0 => return None,
            Some(Exit::Branch { yes, no, .. }) if yes.0 == 0 || no.0 == 0 => return None,
            _ => {}
        }
    }
    for block in &func.blocks {
        for op in &block.operations {
            match op {
                Op::Call { name, .. } | Op::CallUnit { name, .. } if name == &func.name => {
                    return None;
                }
                _ => {}
            }
        }
    }
    let mut const_zero = std::collections::HashSet::new();
    let mut candidate = None;
    for (op_idx, op) in func.blocks[0].operations.iter().enumerate() {
        match op {
            Op::Const { dest, value: celc_mir::sum_layout::Value::U64(0) | celc_mir::sum_layout::Value::I64(0) } => {
                const_zero.insert(*dest);
            }
            Op::VecNew { dest, capacity } if const_zero.contains(capacity) => {
                let ValueShape::Vector(elem) = &func.kinds[dest.0] else {
                    continue;
                };
                if super::needs_deep_clone(elem) || super::packed_stride_info(elem).is_some() {
                    continue;
                }
                let elem_slots = ShapeLayout::of(elem)?.slots.len() as u32;
                let max_len = func.kinds[dest.0].sequence_capacity().ok()? as i64;
                candidate = Some((0usize, op_idx, *dest, elem_slots, max_len));
                break;
            }
            _ => {}
        }
    }
    let (b0, op0, root_reg, elem_slots, max_len) = candidate?;
    let mut aliases = std::collections::HashSet::new();
    aliases.insert(root_reg);
    let mut changed = true;
    while changed {
        changed = false;
        for block in &func.blocks {
            for op in &block.operations {
                match op {
                    Op::Phi { dest, sources } => {
                        if sources.iter().any(|(_, r)| aliases.contains(r))
                            && aliases.insert(*dest) {
                                changed = true;
                            }
                    }
                    Op::VecPush { dest, source, .. } | Op::WithIndex { dest, source, .. } if aliases.contains(source)
                        && aliases.insert(*dest) => {
                            changed = true;
                        }
                    _ => {}
                }
            }
        }
    }
    for (b_idx, block) in func.blocks.iter().enumerate() {
        for (op_idx, op) in block.operations.iter().enumerate() {
            match op {
                Op::Phi { dest, sources } if aliases.contains(dest) => {
                    if !sources.iter().all(|(_, r)| aliases.contains(r)) {
                        return None;
                    }
                }
                Op::VecPush { dest, source, value } if aliases.contains(source) => {
                    if !vector_plan.is_some_and(|p| p.moves_update_source(b_idx, op_idx))
                        || aliases.contains(value)
                        || !aliases.contains(dest)
                    {
                        return None;
                    }
                }
                Op::WithIndex { dest, source, index, value } if aliases.contains(source) => {
                    if !func.kinds[value.0].is_copy_value()
                        || !vector_plan.is_some_and(|p| p.moves_update_source(b_idx, op_idx))
                        || aliases.contains(index)
                        || aliases.contains(value)
                        || !aliases.contains(dest)
                    {
                        return None;
                    }
                }
                Op::Len { source, .. } if aliases.contains(source) => {}
                Op::Index { source, index, .. } if aliases.contains(source) => {
                    if aliases.contains(index) {
                        return None;
                    }
                }
                Op::VecNew { dest, .. } if *dest == root_reg => {}
                other => {
                    if celc_mir::nested::operand_iter(other).any(|r| aliases.contains(&r)) {
                        return None;
                    }
                }
            }
        }
        match &block.exit {
            Some(Exit::Return(r)) if aliases.contains(r) => return None,
            Some(Exit::Branch { condition, .. }) if aliases.contains(condition) => return None,
            Some(Exit::ReturnCaptured { reply, values })
                if reply.iter().chain(values).any(|r| aliases.contains(r)) => return None,
            _ => {}
        }
    }
    Some((b0, op0, elem_slots, max_len, aliases))
}

fn block_in_cycle(func: &Function, start: usize) -> bool {
    let mut visited = vec![false; func.blocks.len()];
    let mut stack = Vec::new();
    if let Some(ft) = func.blocks[start].fault_target {
        stack.push(ft.0);
    }
    match &func.blocks[start].exit {
        Some(Exit::Jump(t)) => stack.push(t.0),
        Some(Exit::Branch { yes, no, .. }) => { stack.push(yes.0); stack.push(no.0); }
        _ => {}
    }
    while let Some(b) = stack.pop() {
        if b == start {
            return true;
        }
        if visited[b] {
            continue;
        }
        visited[b] = true;
        if let Some(ft) = func.blocks[b].fault_target {
            stack.push(ft.0);
        }
        match &func.blocks[b].exit {
            Some(Exit::Jump(t)) => stack.push(t.0),
            Some(Exit::Branch { yes, no, .. }) => { stack.push(yes.0); stack.push(no.0); }
            _ => {}
        }
    }
    false
}

fn find_extra_cached_vecs(
    func: &Function,
    vector_plan: Option<&VectorPlan>,
    exclude: Option<&std::collections::HashSet<Reg>>,
) -> Vec<(usize, usize, u32, i64, std::collections::HashSet<Reg>)> {
    let mut found = Vec::new();
    if func.blocks.is_empty() {
        return found;
    }
    for block in &func.blocks {
        for op in &block.operations {
            match op {
                Op::Call { name, .. } | Op::CallUnit { name, .. } if name == &func.name => {
                    return found;
                }
                _ => {}
            }
        }
    }
    for (b0, block) in func.blocks.iter().enumerate() {
        if block_in_cycle(func, b0) {
            continue;
        }
        for (op0, op) in block.operations.iter().enumerate() {
            let Op::VecNew { dest, .. } = op else { continue };
            if exclude.is_some_and(|ex| ex.contains(dest)) {
                continue;
            }
            if found.iter().any(|(_, _, _, _, al): &(usize, usize, u32, i64, std::collections::HashSet<Reg>)| al.contains(dest)) {
                continue;
            }
            let ValueShape::Vector(elem) = &func.kinds[dest.0] else {
                continue;
            };
            if super::needs_deep_clone(elem) || super::packed_stride_info(elem).is_some() {
                continue;
            }
            let Some(layout) = ShapeLayout::of(elem) else { continue };
            let elem_slots = layout.slots.len() as u32;
            let Ok(max_len_u) = func.kinds[dest.0].sequence_capacity() else { continue };
            let max_len = max_len_u as i64;
            let root_reg = *dest;
            let mut aliases = std::collections::HashSet::new();
            aliases.insert(root_reg);
            let mut changed = true;
            while changed {
                changed = false;
                for blk in &func.blocks {
                    for o in &blk.operations {
                        match o {
                            Op::Phi { dest: pd, sources } => {
                                if sources.iter().any(|(_, r)| aliases.contains(r)) && aliases.insert(*pd) {
                                    changed = true;
                                }
                            }
                            Op::VecPush { dest: pd, source, .. } | Op::WithIndex { dest: pd, source, .. }
                                if aliases.contains(source)
                                && aliases.insert(*pd) => {
                                    changed = true;
                                }
                            _ => {}
                        }
                    }
                }
            }
            let mut valid = true;
            'check: for (bi, blk) in func.blocks.iter().enumerate() {
                for (oi, o) in blk.operations.iter().enumerate() {
                    match o {
                        Op::Phi { dest: pd, sources } if aliases.contains(pd) => {
                            if !sources.iter().all(|(_, r)| aliases.contains(r)) {
                                valid = false;
                                break 'check;
                            }
                        }
                        Op::VecPush { dest: pd, source, value } if aliases.contains(source) => {
                            if aliases.contains(value)
                                || !aliases.contains(pd)
                                || !vector_plan.is_some_and(|p| p.moves_update_source(bi, oi))
                            {
                                valid = false;
                                break 'check;
                            }
                        }
                        Op::WithIndex { dest: pd, source, index, value } if aliases.contains(source) => {
                            if !func.kinds[value.0].is_copy_value()
                                || !vector_plan.is_some_and(|p| p.moves_update_source(bi, oi))
                                || aliases.contains(index)
                                || aliases.contains(value)
                                || !aliases.contains(pd)
                            {
                                valid = false;
                                break 'check;
                            }
                        }
                        Op::Len { source, .. } if aliases.contains(source) => {}
                        Op::Index { source, index, .. } if aliases.contains(source) => {
                            if aliases.contains(index) {
                                valid = false;
                                break 'check;
                            }
                        }
                        Op::VecNew { dest: pd, .. } if *pd == root_reg => {}
                        other => {
                            if celc_mir::nested::operand_iter(other).any(|r| aliases.contains(&r)) {
                                valid = false;
                                break 'check;
                            }
                        }
                    }
                }
                match &blk.exit {
                    Some(Exit::Return(r)) if aliases.contains(r) => { valid = false; break 'check; }
                    Some(Exit::Branch { condition, .. }) if aliases.contains(condition) => { valid = false; break 'check; }
                    Some(Exit::ReturnCaptured { reply, values })
                        if reply.iter().chain(values).any(|r| aliases.contains(r)) => { valid = false; break 'check; }
                    _ => {}
                }
            }
            if valid {
                found.push((b0, op0, elem_slots, max_len, aliases));
                if found.len() >= 3 {
                    return found;
                }
            }
        }
    }
    found
}

/// Thread jumps/branches across pure zero-cost constant-folding blocks (e.g.
/// pattern_is_cons -> == 0 -> == 0 chains) when the target has no Phis.
fn shape_contains_binary(shape: &ValueShape) -> bool {
    match shape {
        ValueShape::Binary => true,
        ValueShape::Vector(e)
        | ValueShape::Map(e)
        | ValueShape::Array(e, _)
        | ValueShape::Slice(e)
        | ValueShape::Option(e) => shape_contains_binary(e),
        ValueShape::Result(ok, err) => shape_contains_binary(ok) || shape_contains_binary(err),
        ValueShape::Struct { name, fields } => {
            name.starts_with("__cel_owned_")
                || name.starts_with("__cel_heap_")
                || fields.iter().any(|(_, f)| shape_contains_binary(f))
        }
        ValueShape::Enum { variants, .. } => {
            variants.iter().any(|(_, v)| v.as_ref().is_some_and(shape_contains_binary))
        }
        _ => false,
    }
}

fn list_fn_name(name: &str) -> Option<&str> {
    let base_name = name.strip_prefix("__cel_mono_").unwrap_or(name);
    base_name
        .strip_prefix("std_list__")
        .or_else(|| base_name.strip_prefix("__cel_mod_3_std_4_list__"))
}

#[inline]
pub(super) fn strip_std_term_fn(fname: &str) -> Option<&str> {
    let b = fname.strip_prefix("__cel_mono_").unwrap_or(fname);
    let tf = b
        .strip_prefix("std::term::")
        .or_else(|| b.strip_prefix("term::"))
        .or_else(|| b.strip_prefix("std_term::"))
        .or_else(|| b.strip_prefix("std_term__"))
        .or_else(|| b.strip_prefix("__cel_mod_3_std_4_term__"))
        .or_else(|| b.strip_prefix("__cel_mod_4_term__"))?;
    Some(tf.strip_prefix("__cel_mono_").unwrap_or(tf))
}

#[inline]
fn is_copy_or_heap_handle(shape: &ValueShape) -> bool {
    if !super::needs_deep_clone(shape) && shape.is_copy_value() {
        return true;
    }
    if let ValueShape::Struct { name, fields } = shape {
        if name.starts_with("__cel_heap_")
            && fields.len() == 1
            && fields[0].0 == "__cel_heap_bytes"
            && fields[0].1 == ValueShape::Binary
        {
            return true;
        }
    }
    false
}

#[inline]
pub(super) fn is_std_term_unbox_fn(fname: &str) -> bool {
    strip_std_term_fn(fname).is_some_and(|tf| tf == "unbox_term" || tf.starts_with("unbox_term__"))
}

fn is_readonly_param(func: &Function, param_idx: usize) -> bool {
    is_readonly_param_depth(func, None, param_idx, 0)
}

fn is_readonly_param_depth(
    func: &Function,
    functions: Option<&HashMap<&str, &Function>>,
    param_idx: usize,
    depth: u8,
) -> bool {
    let Some(&param_reg) = func.parameters.get(param_idx) else {
        return false;
    };
    let param_shape = &func.kinds[param_reg.0];
    if param_shape.is_copy_value() {
        return true;
    }
    let mut tainted = std::collections::HashSet::new();
    tainted.insert(param_reg);
    let mut changed = true;
    while changed {
        changed = false;
        for block in &func.blocks {
            for op in &block.operations {
                match op {
                    Op::Field { dest, source, .. }
                    | Op::Extract { dest, source, .. }
                    | Op::Index { dest, source, .. }
                    | Op::MapGet { dest, source, .. }
                    | Op::Clone { dest, source }
                    | Op::VecClone { dest, source }
                        if tainted.contains(source) && !func.kinds[dest.0].is_copy_value() =>
                    {
                        if tainted.insert(*dest) {
                            changed = true;
                        }
                    }
                    Op::Call { dest, name, args }
                        if args.len() == 1
                            && tainted.contains(&args[0])
                            && !func.kinds[dest.0].is_copy_value()
                            && (matches!(
                                super::heap_cells::classify_heap_intrinsic(name),
                                Some(super::heap_cells::HeapIntrinsic::HeapUnpack)
                            ) || is_std_term_unbox_fn(name)) =>
                    {
                        if tainted.insert(*dest) {
                            changed = true;
                        }
                    }
                    Op::Phi { dest, sources }
                        if !func.kinds[dest.0].is_copy_value()
                            && sources.iter().any(|(_, s)| tainted.contains(s))
                        && tainted.insert(*dest) =>
                    {
                        changed = true;
                    }
                    _ => {}
                }
            }
        }
    }
    for block in &func.blocks {
        for op in &block.operations {
            match op {
                Op::Field { .. }
                | Op::Extract { .. }
                | Op::Phi { .. }
                | Op::Clone { .. }
                | Op::TextClone { .. }
                | Op::VecClone { .. } => {}
                Op::Len { .. }
                | Op::Capacity { .. }
                | Op::Equal { .. }
                | Op::Test { .. }
                | Op::TextQuery { .. }
                | Op::MapGet { .. }
                | Op::Index { .. } => {}
                Op::MapRemove { source, .. } if !tainted.contains(source) => {}
                Op::MapPut { source, value, .. }
                    if !tainted.contains(source) && !tainted.contains(value) => {}
                Op::Call { dest, name, args } => {
                    let ok = (matches!(
                        super::codecs::operation(name),
                        Some(super::codecs::Codec::Value(_))
                    ) && func.kinds[dest.0].is_copy_value())
                        || super::host_call::direct_table_op(name).is_some()
                        || matches!(
                            super::heap_cells::classify_heap_intrinsic(name),
                            Some(super::heap_cells::HeapIntrinsic::HeapUnpack)
                        )
                        || is_std_term_unbox_fn(name)
                        || (depth > 0
                            && functions
                                .and_then(|fns| fns.get(name.as_str()))
                                .is_some_and(|callee| {
                                    args.iter().enumerate().all(|(idx, a)| {
                                        !tainted.contains(a)
                                            || is_readonly_param_depth(
                                                callee,
                                                functions,
                                                idx,
                                                depth - 1,
                                            )
                                    })
                                }));
                    if !ok && celc_mir::nested::operand_iter(op).any(|r| tainted.contains(&r)) {
                        return false;
                    }
                }
                _ => {
                    if celc_mir::nested::operand_iter(op).any(|r| tainted.contains(&r)) {
                        return false;
                    }
                }
            }
        }
        match &block.exit {
            Some(Exit::Return(r)) if tainted.contains(r) => return false,
            Some(Exit::ReturnCaptured { reply, values })
                if reply.iter().chain(values).any(|r| tainted.contains(r)) =>
            {
                return false;
            }
            _ => {}
        }
    }
    true
}


pub(super) fn emit_inline_term_unbox(
    builder: &mut FunctionBuilder,
    helpers: &mut RuntimeHelperRefs<'_>,
    ctx_ptr: ClifVal,
    fault_block: Block,
    op_id: u32,
    shape_id: u32,
    h_raw: ClifVal,
    elide: bool,
    dest_slots: &[cranelift_codegen::ir::Type],
) -> Vec<ClifVal> {
    let h_ty = builder.func.dfg.value_type(h_raw);
    let h = pack_slot_to_i64(builder, h_raw, h_ty);
    let top2 = builder.ins().ushr_imm(h, 62);
    let is_arena = builder.ins().icmp_imm(IntCC::Equal, top2, 1);

    let check_bounds_blk = builder.create_block();
    let check_shape_blk = builder.create_block();
    let fast_blk = builder.create_block();
    let slow_blk = builder.create_block();
    builder.set_cold_block(slow_blk);
    let done_blk = builder.create_block();
    for &ty in dest_slots {
        builder.append_block_param(done_blk, ty);
    }

    builder.ins().brif(is_arena, check_bounds_blk, &[], slow_blk, &[]);

    builder.switch_to_block(check_bounds_blk);
    let idx = builder.ins().band_imm(h, !(super::term_arena::TERM_ARENA_BIT as i64));
    let word_off = builder.ins().ishl_imm(idx, 2);
    let tn_len = builder.ins().load(types::I64, MemFlags::trusted(), ctx_ptr, super::OFF_TERM_NODES_LEN);
    let in_bounds = builder.ins().icmp(IntCC::UnsignedLessThan, word_off, tn_len);
    builder.ins().brif(in_bounds, check_shape_blk, &[], slow_blk, &[]);

    builder.switch_to_block(check_shape_blk);
    let ptr_ty = builder.func.dfg.value_type(ctx_ptr);
    let tn_ptr = builder.ins().load(ptr_ty, MemFlags::trusted(), ctx_ptr, super::OFF_TERM_NODES_PTR);
    let byte_off = builder.ins().ishl_imm(word_off, 3);
    let node_ptr = builder.ins().iadd(tn_ptr, byte_off);
    let stored_sid = builder.ins().load(types::I64, MemFlags::trusted(), node_ptr, 0);
    let sid_ok = builder.ins().icmp_imm(IntCC::Equal, stored_sid, i64::from(shape_id));
    let tag = builder.ins().load(types::I64, MemFlags::trusted(), node_ptr, 8);
    let can_inline = if elide {
        sid_ok
    } else {
        // Scalar Term variants (`tag < 6 || tag > 10`) need zero container handle cloning!
        let tag_minus_6 = builder.ins().iadd_imm(tag, -6);
        let is_scalar = builder.ins().icmp_imm(IntCC::UnsignedGreaterThan, tag_minus_6, 4);
        builder.ins().band(sid_ok, is_scalar)
    };
    builder.ins().brif(can_inline, fast_blk, &[], slow_blk, &[]);

    builder.switch_to_block(fast_blk);
    let w0 = builder.ins().load(types::I64, MemFlags::trusted(), node_ptr, 16);
    let w1 = builder.ins().load(types::I64, MemFlags::trusted(), node_ptr, 24);
    let z0 = builder.ins().iconst(types::I64, 0);
    let f0 = unpack_slot_from_i64(builder, z0, dest_slots[0]);
    let f1 = unpack_slot_from_i64(builder, tag, dest_slots[1]);
    let f2 = unpack_slot_from_i64(builder, w0, dest_slots[2]);
    let f3 = unpack_slot_from_i64(builder, w1, dest_slots[3]);
    builder.ins().jump(done_blk, &[f0, f1, f2, f3]);

    builder.switch_to_block(slow_blk);
    let oid = builder.ins().iconst(types::I32, i64::from(op_id));
    let eflag = builder.ins().iconst(types::I8, i64::from(elide));
    let call = helpers.call_term_unbox_fast(builder, &[ctx_ptr, oid, h, eflag]);
    let st_raw = builder.inst_results(call)[0];
    let st = call_fault(builder, st_raw);
    let failed = builder.ins().icmp_imm(IntCC::NotEqual, st, 0);
    let slow_ok = builder.create_block();
    builder.set_cold_block(slow_ok);
    builder.ins().brif(failed, fault_block, &[st], slow_ok, &[]);
    builder.switch_to_block(slow_ok);
    let rtag = load_slot(builder, ctx_ptr, OFF_RET_SLOTS, 0);
    let t0 = load_slot(builder, ctx_ptr, OFF_RET_SLOTS, 8);
    let t1 = load_slot(builder, ctx_ptr, OFF_RET_SLOTS, 16);
    let t2 = load_slot(builder, ctx_ptr, OFF_RET_SLOTS, 24);
    let s0 = unpack_slot_from_i64(builder, rtag, dest_slots[0]);
    let s1 = unpack_slot_from_i64(builder, t0, dest_slots[1]);
    let s2 = unpack_slot_from_i64(builder, t1, dest_slots[2]);
    let s3 = unpack_slot_from_i64(builder, t2, dest_slots[3]);
    builder.ins().jump(done_blk, &[s0, s1, s2, s3]);

    builder.switch_to_block(done_blk);
    builder.block_params(done_blk).to_vec()
}

pub(super) fn find_elided_clones(
    func: &Function,
    functions: &HashMap<&str, &Function>,
) -> std::collections::HashSet<Reg> {
    if !celc_mir::clone_elision::clone_elision_enabled() {
        return std::collections::HashSet::new();
    }
    let n_blocks = func.blocks.len();
    let mut succs: Vec<Vec<usize>> = vec![Vec::new(); n_blocks];
    for (bi, block) in func.blocks.iter().enumerate() {
        match block.exit {
            Some(Exit::Jump(t)) => {
                succs[bi].push(t.0);
            }
            Some(Exit::Branch { yes, no, .. }) => {
                succs[bi].push(yes.0);
                if no.0 != yes.0 {
                    succs[bi].push(no.0);
                }
            }
            _ => {}
        }
        if let Some(ft) = block.fault_target {
            if !succs[bi].contains(&ft.0) {
                succs[bi].push(ft.0);
            }
        }
    }

    let mut def_counts = vec![0usize; func.kinds.len()];
    for &p in &func.parameters {
        if p.0 < def_counts.len() {
            def_counts[p.0] += 1;
        }
    }
    for blk in &func.blocks {
        for o in &blk.operations {
            for r in celc_mir::nested::defined_register_iter(o) {
                if r.0 < def_counts.len() {
                    def_counts[r.0] += 1;
                }
            }
        }
    }

    let readonly_cache = std::cell::RefCell::new(std::collections::HashMap::<(usize, usize), bool>::new());
    let op_is_readonly_on = |op: &Op, set: &std::collections::HashSet<Reg>| -> bool {
        match op {
            Op::Field { .. }
            | Op::Phi { .. }
            | Op::Clone { .. }
            | Op::TextClone { .. }
            | Op::VecClone { .. } => true,
            Op::Len { .. }
            | Op::Capacity { .. }
            | Op::Equal { .. }
            | Op::Test { .. }
            | Op::TextQuery { .. }
            | Op::MapGet { .. }
            | Op::Index { .. } => true,
            Op::MapRemove { source, .. } => !set.contains(source),
            Op::MapPut { source, value, .. } => !set.contains(source) && !set.contains(value),
            Op::WithIndex { source, value, .. }
                if matches!(func.kinds[source.0], ValueShape::Map(_)) =>
            {
                !set.contains(source) && !set.contains(value)
            }
            Op::Extract { .. } => true,
            Op::Call { dest, name, args } => {
                if (matches!(super::codecs::operation(name), Some(super::codecs::Codec::Value(_))) && func.kinds[dest.0].is_copy_value())
                    || super::host_call::direct_table_op(name).is_some()
                    || matches!(
                        super::heap_cells::classify_heap_intrinsic(name),
                        Some(super::heap_cells::HeapIntrinsic::HeapUnpack)
                    )
                    || is_std_term_unbox_fn(name)
                {
                    true
                } else if let Some(callee) = functions.get(name.as_str()) {
                    let callee_key = (*callee as *const Function) as usize;
                    args.iter().enumerate().all(|(idx, a)| {
                        if !set.contains(a) {
                            return true;
                        }
                        if let Some(&cached) = readonly_cache.borrow().get(&(callee_key, idx)) {
                            return cached;
                        }
                        let ro = is_readonly_param_depth(callee, Some(functions), idx, 2);
                        readonly_cache.borrow_mut().insert((callee_key, idx), ro);
                        ro
                    })
                } else {
                    false
                }
            }
            _ => false,
        }
    };

    let is_term_unbox_fn = is_std_term_unbox_fn;

    let mut elided = std::collections::HashSet::new();
    for pass in 0..2u8 {
      for (def_b, block) in func.blocks.iter().enumerate() {
        for (def_oi, op) in block.operations.iter().enumerate() {
            let mut is_immutable_heap_unbox = false;
            let (dest, source) = if pass == 0 {
                match op {
                    Op::Clone { dest, source }
                    | Op::TextClone { dest, source }
                    | Op::VecClone { dest, source }
                        if !func.kinds[source.0].is_copy_value() =>
                    {
                        (dest, source)
                    }
                    _ => continue,
                }
            } else {
                match op {
                    Op::Index { dest, source, .. }
                        if matches!(
                            func.kinds[source.0],
                            ValueShape::Vector(_)
                                | ValueShape::Array(_, _)
                                | ValueShape::Slice(_)
                                | ValueShape::Map(_)
                        ) && !func.kinds[dest.0].is_copy_value() =>
                    {
                        (dest, source)
                    }
                    Op::MapGet { dest, source, .. }
                        if matches!(func.kinds[source.0], ValueShape::Map(_))
                            && !func.kinds[dest.0].is_copy_value() =>
                    {
                        (dest, source)
                    }
                    Op::Call { dest, name, args }
                        if args.len() == 1
                            && !func.kinds[dest.0].is_copy_value()
                            && (matches!(
                                super::heap_cells::classify_heap_intrinsic(name),
                                Some(super::heap_cells::HeapIntrinsic::HeapUnpack)
                            ) || is_term_unbox_fn(name)) =>
                    {
                        is_immutable_heap_unbox = true;
                        (dest, &args[0])
                    }
                    _ => continue,
                }
            };
            // 1. Collect all non-copy registers derived from `dest` (including transitive Index borrows).
            let mut tainted = std::collections::HashSet::new();
            tainted.insert(*dest);
            let mut changed = true;
            while changed {
                changed = false;
                for blk in &func.blocks {
                    for o in &blk.operations {
                        match o {
                            Op::Extract { dest: d, source: s, variant }
                                if tainted.contains(s)
                                    && !is_copy_or_heap_handle(&func.kinds[d.0])
                                    && !(is_immutable_heap_unbox
                                        && matches!(func.kinds[s.0], ValueShape::Result(_, _))
                                        && matches!(
                                            variant,
                                            celc_mir::sum_layout::SumVariant::Err
                                        )) =>
                            {
                                if tainted.insert(*d) {
                                    changed = true;
                                }
                            }
                            Op::Field { dest: d, source: s, .. }
                            | Op::MapGet { dest: d, source: s, .. }
                            | Op::Index { dest: d, source: s, .. }
                                if tainted.contains(s) && !is_copy_or_heap_handle(&func.kinds[d.0]) =>
                            {
                                if tainted.insert(*d) {
                                    changed = true;
                                }
                            }
                            Op::Clone { dest: d, source: s }
                            | Op::TextClone { dest: d, source: s }
                            | Op::VecClone { dest: d, source: s }
                                if (pass == 0 || elided.contains(d))
                                    && tainted.contains(s)
                                    && !is_copy_or_heap_handle(&func.kinds[d.0]) =>
                            {
                                if tainted.insert(*d) {
                                    changed = true;
                                }
                            }
                            Op::Phi { dest: d, sources }
                                if !is_copy_or_heap_handle(&func.kinds[d.0])
                                    && sources.iter().any(|(_, s)| tainted.contains(s))
                                && tainted.insert(*d) => {
                                    changed = true;
                                }
                            _ => {}
                        }
                    }
                }
            }
            if !is_immutable_heap_unbox
                && tainted.iter().any(|r| def_counts.get(r.0).copied().unwrap_or(0) != 1)
            {
                continue;
            }

            // 2. Verify every use of `tainted` is strictly read-only.
            let mut ro_ok = true;
            let mut any_use = false;
            for blk in &func.blocks {
                for o in &blk.operations {
                    let touches = match o {
                        Op::Phi { sources, .. } => sources.iter().any(|(_, r)| tainted.contains(r)),
                        _ => celc_mir::nested::operand_iter(o).any(|r| tainted.contains(&r)),
                    };
                    if touches {
                        any_use = true;
                        if !op_is_readonly_on(o, &tainted) {
                            ro_ok = false;
                            break;
                        }
                    }
                }
                if !ro_ok {
                    break;
                }
                match &blk.exit {
                    Some(Exit::Return(r)) if tainted.contains(r) => {
                        ro_ok = false;
                        break;
                    }
                    Some(Exit::ReturnCaptured { reply, values })
                        if reply.iter().chain(values).any(|r| tainted.contains(r)) =>
                    {
                        ro_ok = false;
                        break;
                    }
                    _ => {}
                }
            }
            if !ro_ok || !any_use {
                continue;
            }
            if is_immutable_heap_unbox {
                // Backing `Heap<T>` cells (`FastHostCell` / `TermArena`) are immutable forever once allocated,
                // so no container mutation can ever overwrite `source`'s payload while `tainted` is read-only.
                elided.insert(*dest);
                continue;
            }

            // 3. Exact instruction-level backward liveness of `tainted` registers across the CFG.
            //    This allows eliding `d = clone(m); get(d); put(m)` in the same basic block
            //    while conservatively rejecting any mutation of `source` while `tainted` is still live.
            let mut phi_edge_uses: Vec<std::collections::HashSet<Reg>> =
                vec![std::collections::HashSet::new(); n_blocks];
            for s_blk in &func.blocks {
                for o in &s_blk.operations {
                    if let Op::Phi { sources, .. } = o {
                        for &(pred, r) in sources {
                            if tainted.contains(&r) && pred.0 < n_blocks {
                                phi_edge_uses[pred.0].insert(r);
                            }
                        }
                    }
                }
            }
            let mut live_in: Vec<std::collections::HashSet<Reg>> =
                vec![std::collections::HashSet::new(); n_blocks];
            let mut live_out: Vec<std::collections::HashSet<Reg>> =
                vec![std::collections::HashSet::new(); n_blocks];
            let mut lchanged = true;
            while lchanged {
                lchanged = false;
                for bi in (0..n_blocks).rev() {
                    let mut new_out = phi_edge_uses[bi].clone();
                    for &succ in &succs[bi] {
                        for &r in &live_in[succ] {
                            new_out.insert(r);
                        }
                    }
                    let mut cur = new_out.clone();
                    for o in func.blocks[bi].operations.iter().rev() {
                        if matches!(o, Op::Phi { .. }) {
                            continue;
                        }
                        for d in celc_mir::nested::defined_register_iter(o) {
                            cur.remove(&d);
                        }
                        for u in celc_mir::nested::operand_iter(o) {
                            if tainted.contains(&u) {
                                cur.insert(u);
                            }
                        }
                    }
                    for o in &func.blocks[bi].operations {
                        if let Op::Phi { dest: pd, .. } = o {
                            cur.remove(pd);
                        }
                    }
                    if new_out != live_out[bi] {
                        live_out[bi] = new_out;
                        lchanged = true;
                    }
                    if cur != live_in[bi] {
                        live_in[bi] = cur;
                        lchanged = true;
                    }
                }
            }

            // 4. Collect non-copy aliases of `source` (excluding `tainted`, propagating across
            //    already-elided clones) and ensure none is mutated while `tainted` is live.
            let mut src_aliases = std::collections::HashSet::new();
            src_aliases.insert(*source);
            let mut schanged = true;
            while schanged {
                schanged = false;
                for blk in &func.blocks {
                    for o in &blk.operations {
                        match o {
                            Op::Clone { dest: d, source: s }
                            | Op::TextClone { dest: d, source: s }
                            | Op::VecClone { dest: d, source: s }
                                if elided.contains(d) =>
                            {
                                if src_aliases.contains(s)
                                    && !tainted.contains(d)
                                    && !func.kinds[d.0].is_copy_value()
                                    && src_aliases.insert(*d)
                                {
                                    schanged = true;
                                }
                                if src_aliases.contains(d)
                                    && !tainted.contains(s)
                                    && !func.kinds[s.0].is_copy_value()
                                    && src_aliases.insert(*s)
                                {
                                    schanged = true;
                                }
                            }
                            Op::Field { dest: d, source: s, .. } => {
                                if src_aliases.contains(s)
                                    && !tainted.contains(d)
                                    && !func.kinds[d.0].is_copy_value()
                                    && src_aliases.insert(*d)
                                {
                                    schanged = true;
                                }
                                if src_aliases.contains(d)
                                    && !tainted.contains(s)
                                    && !func.kinds[s.0].is_copy_value()
                                    && src_aliases.insert(*s)
                                {
                                    schanged = true;
                                }
                            }
                            Op::Index { dest: d, source: s, .. }
                            | Op::MapGet { dest: d, source: s, .. }
                            | Op::Extract { dest: d, source: s, .. } => {
                                if src_aliases.contains(d)
                                    && !tainted.contains(s)
                                    && !func.kinds[s.0].is_copy_value()
                                    && src_aliases.insert(*s)
                                {
                                    schanged = true;
                                }
                            }
                            Op::Phi { dest: d, sources } => {
                                if !tainted.contains(d)
                                    && !func.kinds[d.0].is_copy_value()
                                    && sources.iter().any(|(_, s)| src_aliases.contains(s))
                                    && src_aliases.insert(*d)
                                {
                                    schanged = true;
                                }
                                if src_aliases.contains(d) {
                                    for (_, s) in sources {
                                        if !tainted.contains(s)
                                            && !func.kinds[s.0].is_copy_value()
                                            && src_aliases.insert(*s)
                                        {
                                            schanged = true;
                                        }
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }

            let mut src_safe = true;
            for (bi, blk) in func.blocks.iter().enumerate() {
                let mut cur = live_out[bi].clone();
                for (oi, o) in blk.operations.iter().enumerate().rev() {
                    if matches!(o, Op::Phi { .. }) {
                        continue;
                    }
                    let uses_tainted = celc_mir::nested::operand_iter(o).any(|r| tainted.contains(&r));
                    let tainted_live_here =
                        (!cur.is_empty() || uses_tainted) && !(bi == def_b && oi == def_oi);
                    if tainted_live_here
                        && celc_mir::nested::operand_iter(o).any(|r| src_aliases.contains(&r))
                        && !op_is_readonly_on(o, &src_aliases)
                    {
                        src_safe = false;
                        break;
                    }
                    for d in celc_mir::nested::defined_register_iter(o) {
                        cur.remove(&d);
                    }
                    for u in celc_mir::nested::operand_iter(o) {
                        if tainted.contains(&u) {
                            cur.insert(u);
                        }
                    }
                }
                if !src_safe {
                    break;
                }
            }
            if src_safe {
                elided.insert(*dest);
            }
        }
      }
    }

    // Pass 3: Same-block single-use owned producer (`Op::Index` / `Op::MapGet` that was NOT borrow-elided)
    // feeding `Op::Clone { dest: d2, source: d1 }` transfers ownership directly without double-cloning.
    let mut use_counts = vec![0usize; func.kinds.len()];
    for blk in &func.blocks {
        for o in &blk.operations {
            match o {
                Op::Phi { sources, .. } => {
                    for &(_, r) in sources {
                        if r.0 < use_counts.len() {
                            use_counts[r.0] += 1;
                        }
                    }
                }
                _ => {
                    for r in celc_mir::nested::operand_iter(o) {
                        if r.0 < use_counts.len() {
                            use_counts[r.0] += 1;
                        }
                    }
                }
            }
        }
        match &blk.exit {
            Some(Exit::Return(r)) | Some(Exit::Branch { condition: r, .. }) => {
                if r.0 < use_counts.len() {
                    use_counts[r.0] += 1;
                }
            }
            Some(Exit::ReturnCaptured { reply, values }) => {
                for r in reply.iter().chain(values) {
                    if r.0 < use_counts.len() {
                        use_counts[r.0] += 1;
                    }
                }
            }
            _ => {}
        }
    }
    for blk in &func.blocks {
        let mut owned_fresh: std::collections::HashSet<Reg> = std::collections::HashSet::new();
        for o in &blk.operations {
            match o {
                Op::Index { dest: d1, source: s1, .. }
                    if matches!(
                        func.kinds[s1.0],
                        ValueShape::Vector(_)
                            | ValueShape::Array(_, _)
                            | ValueShape::Slice(_)
                            | ValueShape::Map(_)
                    ) && !func.kinds[d1.0].is_copy_value()
                        && !elided.contains(d1)
                        && def_counts.get(d1.0).copied() == Some(1)
                        && use_counts.get(d1.0).copied() == Some(1) =>
                {
                    owned_fresh.insert(*d1);
                }
                Op::MapGet { dest: d1, source: s1, .. }
                    if matches!(func.kinds[s1.0], ValueShape::Map(_))
                        && !func.kinds[d1.0].is_copy_value()
                        && !elided.contains(d1)
                        && def_counts.get(d1.0).copied() == Some(1)
                        && use_counts.get(d1.0).copied() == Some(1) =>
                {
                    owned_fresh.insert(*d1);
                }
                Op::Clone { dest: d2, source: s }
                | Op::TextClone { dest: d2, source: s }
                | Op::VecClone { dest: d2, source: s }
                    if owned_fresh.remove(s) =>
                {
                    elided.insert(*d2);
                }
                _ => {}
            }
        }
    }

    elided
}

fn is_readonly_list_scan(func: &Function) -> bool {
    let mut has_pattern_tail = false;
    for block in &func.blocks {
        for op in &block.operations {
            if let Op::Call { name, .. } | Op::CallUnit { name, .. } = op {
                if classify_heap_intrinsic(name) == Some(HeapIntrinsic::HeapUnpack) {
                    has_pattern_tail = true;
                    continue;
                }
                if let Some(lf) = list_fn_name(name) {
                    if lf == "pattern_tail"
                        || lf.starts_with("pattern_tail<")
                        || lf.starts_with("pattern_tail__")
                    {
                        has_pattern_tail = true;
                        continue;
                    }
                    if lf.starts_with("pattern_is_cons") || lf == "pattern_head"
                        || lf.starts_with("pattern_head<")
                        || lf.starts_with("pattern_head__")
                        || lf == "read_pattern_tail"
                        || lf.starts_with("read_pattern_tail<")
                        || lf.starts_with("read_pattern_tail__")
                    {
                        continue;
                    }
                }
                return false;
            }
        }
    }
    has_pattern_tail
}

struct ReverseConsLoop {
    pre_block: usize,
    hdr_block: usize,
    hdr_cost: u64,
    i_phi: Reg,
    list_phi: Reg,
    elem_slots: usize,
    list_slots: Vec<types::Type>,
}

fn find_reverse_cons_loop(
    func: &Function,
    block_phis: &[Vec<(Reg, Vec<(celc_mir::nested::Block, Reg)>)>],
    predecessors: &[usize],
    costs: &[u64],
    sv_aliases: &std::collections::HashSet<Reg>,
) -> Option<ReverseConsLoop> {
    for (hdr_idx, hdr) in func.blocks.iter().enumerate() {
        if predecessors[hdr_idx] != 2 || block_phis[hdr_idx].is_empty() {
            continue;
        }
        let Some(Exit::Branch { condition, yes: body_id, .. }) = hdr.exit else {
            continue;
        };
        let body_idx = body_id.0;
        if body_idx == hdr_idx || costs[body_idx] != 0 {
            continue;
        }
        let mut const_zeros = std::collections::HashSet::new();
        let mut i_phi = None;
        for op in &hdr.operations {
            match op {
                Op::Const { dest, value: celc_mir::sum_layout::Value::U64(0) } => {
                    const_zeros.insert(*dest);
                }
                Op::Binary { dest, op: celc_mir::nested::Binary::Greater, left, right }
                    if *dest == condition && const_zeros.contains(right) =>
                {
                    i_phi = Some(*left);
                }
                Op::Binary { dest, op: celc_mir::nested::Binary::Less, left, right }
                    if *dest == condition && const_zeros.contains(left) =>
                {
                    i_phi = Some(*right);
                }
                _ => {}
            }
        }
        let Some(i_phi) = i_phi else { continue; };

        let body = &func.blocks[body_idx];
        let mut const_ones = std::collections::HashSet::new();
        let mut i_next = None;
        let mut elem_reg = None;
        let mut cons_res = None;
        let mut list_phi = None;
        let mut ok_cond: Option<(Reg, bool)> = None; // (cond_reg, true_means_ok)
        let mut body_ok = true;
        for op in &body.operations {
            match op {
                Op::Const { dest, value: celc_mir::sum_layout::Value::U64(1) } => {
                    const_ones.insert(*dest);
                }
                Op::Const { .. } => {}
                Op::Binary { dest, op: celc_mir::nested::Binary::Subtract, left, right }
                    if *left == i_phi && const_ones.contains(right) =>
                {
                    i_next = Some(*dest);
                }
                Op::Index { dest, source, index }
                    if sv_aliases.contains(source) && Some(*index) == i_next =>
                {
                    elem_reg = Some(*dest);
                }
                Op::Call { dest, name, args }
                    if args.len() == 2
                        && Some(args[0]) == elem_reg
                        && list_fn_name(name).is_some_and(|lf| {
                            lf == "cons" || lf.starts_with("cons<") || lf.starts_with("cons__")
                        }) =>
                {
                    cons_res = Some(*dest);
                    list_phi = Some(args[1]);
                }
                Op::Test { dest, source, variant } if Some(*source) == cons_res => {
                    if let Some((tag, _)) = ShapeLayout::variant_info(&func.kinds[source.0], *variant) {
                        if tag == 0 {
                            ok_cond = Some((*dest, true));
                        } else if tag == 1 {
                            ok_cond = Some((*dest, false));
                        } else {
                            body_ok = false;
                            break;
                        }
                    } else {
                        body_ok = false;
                        break;
                    }
                }
                Op::Clone { dest, source } if ok_cond.is_some_and(|(r, _)| r == *source) => {
                    ok_cond = Some((*dest, ok_cond.unwrap().1));
                }
                _ => {
                    body_ok = false;
                    break;
                }
            }
        }
        if !body_ok {
            continue;
        }
        let (Some(i_next), Some(elem_reg), Some(cons_res), Some(list_phi), Some((ok_cond, true_is_ok))) =
            (i_next, elem_reg, cons_res, list_phi, ok_cond)
        else {
            continue;
        };
        let Some(Exit::Branch { condition: bcond, yes, no }) = body.exit else {
            continue;
        };
        let ok_id = if true_is_ok { yes } else { no };
        if bcond != ok_cond || costs[ok_id.0] != 0 {
            continue;
        }
        let ok_blk = &func.blocks[ok_id.0];
        if ok_blk.exit != Some(Exit::Jump(celc_mir::nested::Block(hdr_idx))) {
            continue;
        }
        let mut new_list = None;
        let mut ok_valid = true;
        for op in &ok_blk.operations {
            match op {
                Op::Extract { dest, source, variant } if *source == cons_res && ShapeLayout::variant_info(&func.kinds[source.0], *variant).is_some_and(|(t, _)| t == 0) => {
                    new_list = Some(*dest);
                }
                Op::Clone { dest, source } if Some(*source) == new_list => {
                    new_list = Some(*dest);
                }
                Op::Const { .. } => {}
                _ => {
                    ok_valid = false;
                    break;
                }
            }
        }
        if !ok_valid {
            continue;
        }
        let Some(new_list) = new_list else { continue; };

        let Some(elem_layout) = ShapeLayout::of(&func.kinds[elem_reg.0]) else { continue; };
        let Some(list_layout) = ShapeLayout::of(&func.kinds[list_phi.0]) else { continue; };
        if elem_layout.slots.is_empty()
            || elem_layout.slots.len() > 2
            || !elem_layout.slots.iter().all(|&t| t == types::I64)
            || list_layout.slots.len() != 2 + elem_layout.slots.len()
            || list_layout.slots[0] != types::I8
            || !list_layout.slots[1..].iter().all(|&t| t == types::I64)
        {
            continue;
        }

        let mut pre_block = None;
        let mut saw_i = false;
        let mut saw_list = false;
        let mut phis_ok = true;
        for (dest, sources) in &block_phis[hdr_idx] {
            if sources.len() != 2 {
                phis_ok = false;
                break;
            }
            let Some((_, back_src)) = sources.iter().find(|(b, _)| b.0 == ok_id.0) else {
                phis_ok = false;
                break;
            };
            let Some((pre_id, _)) = sources.iter().find(|(b, _)| b.0 != ok_id.0) else {
                phis_ok = false;
                break;
            };
            if let Some(prev) = pre_block {
                if prev != pre_id.0 {
                    phis_ok = false;
                    break;
                }
            } else {
                pre_block = Some(pre_id.0);
            }
            if *dest == i_phi {
                if *back_src != i_next {
                    phis_ok = false;
                    break;
                }
                saw_i = true;
            } else if *dest == list_phi {
                if *back_src != new_list {
                    phis_ok = false;
                    break;
                }
                saw_list = true;
            } else if *back_src != *dest {
                phis_ok = false;
                break;
            }
        }
        if phis_ok && saw_i && saw_list {
            if let Some(pre_block) = pre_block {
                return Some(ReverseConsLoop {
                    pre_block,
                    hdr_block: hdr_idx,
                    hdr_cost: costs[hdr_idx],
                    i_phi,
                    list_phi,
                    elem_slots: elem_layout.slots.len(),
                    list_slots: list_layout.slots,
                });
            }
        }
    }
    None
}

fn shape_forbids_binary_rewind(shape: &ValueShape) -> bool {
    match shape {
        ValueShape::U64
        | ValueShape::I64
        | ValueShape::Bool
        | ValueShape::Float(_)
        | ValueShape::Narrow(_)
        | ValueShape::Atom
        | ValueShape::Text
        | ValueShape::HeapText
        | ValueShape::Wide(_) => false,
        ValueShape::Option(e) => {
            shape_forbids_binary_rewind(e)
        }
        ValueShape::Result(ok, err) => {
            shape_forbids_binary_rewind(ok) || shape_forbids_binary_rewind(err)
        }
        ValueShape::Struct { name, fields } => {
            name.starts_with("__cel_owned_")
                || name.starts_with("__cel_heap_")
                || fields.iter().any(|(_, f)| shape_forbids_binary_rewind(f))
        }
        ValueShape::Enum { variants, .. } => {
            super::has_indirect_enum_variant(shape)
                || variants
                    .iter()
                    .any(|(_, v)| v.as_ref().is_some_and(shape_forbids_binary_rewind))
        }
        _ => true,
    }
}

fn can_rewind_binaries(
    func: &Function,
    functions: &HashMap<&str, &Function>,
    bridged_callees: &std::collections::HashSet<&str>,
    entry_slice_plan: &BinarySlicePlan,
) -> bool {
    if !func.captures.is_empty()
        || func.signature.result.as_ref().is_some_and(shape_forbids_binary_rewind)
        || func.parameters.iter().any(|r| shape_forbids_binary_rewind(&func.kinds[r.0]))
    {
        return false;
    }
    let mut visited = std::collections::HashSet::new();
    let mut stack = vec![func];
    let mut allocates_binaries = false;
    while let Some(f) = stack.pop() {
        if !visited.insert(f.name.as_str()) {
            continue;
        }
        let is_entry = std::ptr::eq(f, func);
        let mut callee_slice_plan: Option<BinarySlicePlan> = None;
        for (b_idx, block) in f.blocks.iter().enumerate() {
            match &block.exit {
                Some(
                    Exit::Return(_)
                    | Exit::ReturnUnit
                    | Exit::Jump(_)
                    | Exit::Branch { .. }
                    | Exit::Trap,
                ) => {}
                _ => return false,
            }
            for (op_idx, op) in block.operations.iter().enumerate() {
                match op {
                    Op::BinaryNew { .. }
                    | Op::BinaryPush { .. }
                    | Op::BinaryConcat { .. }
                    | Op::VecNew { .. }
                    | Op::VecPush { .. }
                    | Op::MapPut { .. }
                    | Op::MapRemove { .. }
                    => {
                        allocates_binaries = true;
                    }
                    Op::Const { value: celc_mir::sum_layout::Value::Bytes(_), .. } => {
                        allocates_binaries = true;
                    }
                    Op::Slice { source, .. } if f.kinds[source.0] == ValueShape::Binary => {
                        let is_ephemeral = if is_entry {
                            entry_slice_plan.ephemeral.contains(&(b_idx, op_idx))
                        } else {
                            let plan = callee_slice_plan.get_or_insert_with(|| {
                                let elided = find_elided_clones(f, functions);
                                analyze_binary_slices(f, &elided)
                            });
                            plan.ephemeral.contains(&(b_idx, op_idx))
                        };
                        if !is_ephemeral {
                            allocates_binaries = true;
                        }
                    }
                    Op::Call { name, .. } | Op::CallUnit { name, .. } => {
                        if bridged_callees.contains(name.as_str()) {
                            return false;
                        }
                        if super::host_call::recognizes(name) || super::codecs::operation(name).is_some() {
                            allocates_binaries = true;
                        } else if print_builtin_kind(name).is_some()
                            || classify_heap_intrinsic(name).is_some()
                        {
                        } else if let Some(&callee) = functions.get(name.as_str()) {
                            stack.push(callee);
                        } else {
                            return false;
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    allocates_binaries
}

fn shape_forbids_text_rewind(shape: &ValueShape) -> bool {
    match shape {
        ValueShape::U64
        | ValueShape::I64
        | ValueShape::Bool
        | ValueShape::Float(_)
        | ValueShape::Narrow(_)
        | ValueShape::Atom
        | ValueShape::Binary
        | ValueShape::Wide(_) => false,
        ValueShape::Option(e) => shape_forbids_text_rewind(e),
        ValueShape::Result(ok, err) => {
            shape_forbids_text_rewind(ok) || shape_forbids_text_rewind(err)
        }
        ValueShape::Struct { name, fields } => {
            name.starts_with("__cel_owned_")
                || name.starts_with("__cel_heap_")
                || fields.iter().any(|(_, f)| shape_forbids_text_rewind(f))
        }
        ValueShape::Enum { variants, .. } => variants
            .iter()
            .any(|(_, v)| v.as_ref().is_some_and(shape_forbids_text_rewind)),
        _ => true,
    }
}

fn can_rewind_texts(
    func: &Function,
    functions: &HashMap<&str, &Function>,
    bridged_callees: &std::collections::HashSet<&str>,
) -> bool {
    if !func.captures.is_empty()
        || func.signature.result.as_ref().is_some_and(shape_forbids_text_rewind)
        || func.parameters.iter().any(|r| shape_forbids_text_rewind(&func.kinds[r.0]))
    {
        return false;
    }
    let mut visited = std::collections::HashSet::new();
    let mut stack = vec![func];
    let mut allocates_texts = false;
    while let Some(f) = stack.pop() {
        if !visited.insert(f.name.as_str()) {
            continue;
        }
        for block in &f.blocks {
            match &block.exit {
                Some(
                    Exit::Return(_)
                    | Exit::ReturnUnit
                    | Exit::Jump(_)
                    | Exit::Branch { .. }
                    | Exit::Trap,
                ) => {}
                _ => return false,
            }
            for op in &block.operations {
                match op {
                    Op::TextConcat { .. }
                    | Op::TextSplice { .. }
                    | Op::TextTruncate { .. } => {
                        allocates_texts = true;
                    }
                    Op::Slice { source, .. }
                        if matches!(f.kinds[source.0], ValueShape::Text | ValueShape::HeapText) =>
                    {
                        allocates_texts = true;
                    }
                    Op::Call { name, .. } | Op::CallUnit { name, .. } => {
                        if bridged_callees.contains(name.as_str()) {
                            return false;
                        }
                        if super::host_call::recognizes(name) || super::codecs::operation(name).is_some() {
                            allocates_texts = true;
                        } else if print_builtin_kind(name).is_some()
                            || classify_heap_intrinsic(name).is_some()
                        {
                        } else if let Some(&callee) = functions.get(name.as_str()) {
                            stack.push(callee);
                        } else {
                            return false;
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    allocates_texts
}

/// P0-5 (1): Detect in-block Take-Modify-Put chained lvalue updates `r0 = vec[idx]; ...; vec2 = WithIndex(moved, vec, idx, r_end)`
/// where `r0` is linearly modified in-place and stored straight back into `(vec, idx)` without escaping.
fn compute_in_block_lens_indices(
    func: &Function,
    vector_plan: Option<&VectorPlan>,
    elided_clones: &std::collections::HashSet<Reg>,
) -> std::collections::HashSet<(usize, usize)> {
    let mut result = std::collections::HashSet::new();
    let Some(vplan) = vector_plan else {
        return result;
    };
    let mut total_uses = vec![0u32; func.kinds.len()];
    for blk in &func.blocks {
        for op in &blk.operations {
            for r in celc_mir::nested::operand_iter(op) {
                total_uses[r.0] = total_uses[r.0].saturating_add(1);
            }
        }
        match &blk.exit {
            Some(Exit::Return(r)) | Some(Exit::Branch { condition: r, .. }) => {
                total_uses[r.0] = total_uses[r.0].saturating_add(1);
            }
            Some(Exit::ReturnCaptured { reply, values }) => {
                if let Some(r) = reply {
                    total_uses[r.0] = total_uses[r.0].saturating_add(1);
                }
                for r in values {
                    total_uses[r.0] = total_uses[r.0].saturating_add(1);
                }
            }
            _ => {}
        }
    }

    for (bi, blk) in func.blocks.iter().enumerate() {
        let ops = &blk.operations;
        for (oi, op) in ops.iter().enumerate() {
            let Op::Index { dest: r0, source: vec_r, index: idx_r } = op else {
                continue;
            };
            if elided_clones.contains(r0) {
                continue;
            }
            let ValueShape::Vector(elem) = &func.kinds[vec_r.0] else {
                continue;
            };
            if !super::needs_deep_clone(elem) {
                continue;
            }
            // Find matching moved `Op::WithIndex { source: vec_r, index: idx_r, value: r_end }` in same block.
            let mut match_wi = None;
            for (wi, wop) in ops.iter().enumerate().skip(oi + 1) {
                if let Op::WithIndex { source, index, value, .. } = wop {
                    if source == vec_r && index == idx_r && vplan.moves_update_source(bi, wi) {
                        match_wi = Some((wi, *value));
                        break;
                    }
                }
                if celc_mir::nested::operand_iter(wop).any(|r| r == *vec_r || r == *idx_r) {
                    // `idx_r` may be read by arithmetic/scalar checks, only veto if `vec_r` is touched!
                    if celc_mir::nested::operand_iter(wop).any(|r| r == *vec_r) {
                        break;
                    }
                }
            }
            let Some((wi, r_end)) = match_wi else {
                continue;
            };
            // Verify every non-copy register derived from `r0` inside `(oi+1)..=wi` is strictly
            // consumed inside `(oi+1)..=wi` along moved linear updates culminating at `r_end`!
            let mut owned_set = std::collections::HashSet::new();
            owned_set.insert(*r0);
            let mut internal_uses: std::collections::HashMap<Reg, u32> = std::collections::HashMap::new();
            let mut ok = true;
            for (ki, kop) in ops.iter().enumerate().take(wi + 1).skip(oi + 1) {
                let touches: Vec<Reg> = celc_mir::nested::operand_iter(kop)
                    .filter(|r| owned_set.contains(r))
                    .collect();
                if touches.is_empty() {
                    continue;
                }
                for &tr in &touches {
                    *internal_uses.entry(tr).or_insert(0) += 1;
                }
                if ki == wi {
                    if touches.as_slice() != [r_end] {
                        ok = false;
                        break;
                    }
                    continue;
                }
                match kop {
                    Op::Field { dest: d, source: s, .. }
                    | Op::Index { dest: d, source: s, .. }
                    | Op::MapGet { dest: d, source: s, .. }
                        if owned_set.contains(s) =>
                    {
                        if !func.kinds[d.0].is_copy_value() {
                            owned_set.insert(*d);
                        }
                    }
                    Op::WithField { dest: d, source: s, value: v, .. } if owned_set.contains(s) => {
                        // Both `s` and `v` (if derived from `s.field`) flow into `d`.
                        owned_set.insert(*d);
                        let _ = v;
                    }
                    Op::WithIndex { dest: d, source: s, value: v, .. }
                    | Op::VecInsert { dest: d, source: s, value: v, .. }
                    | Op::VecPush { dest: d, source: s, value: v }
                        if owned_set.contains(s) && !owned_set.contains(v) && vplan.moves_update_source(bi, ki) =>
                    {
                        owned_set.insert(*d);
                    }
                    Op::MapPut { dest: d, source: s, key: k, value: v }
                        if owned_set.contains(s)
                            && !owned_set.contains(k)
                            && !owned_set.contains(v)
                            && vplan.moves_update_source(bi, ki) =>
                    {
                        owned_set.insert(*d);
                    }
                    Op::Len { .. } | Op::Capacity { .. } | Op::Test { .. } => {}
                    _ => {
                        ok = false;
                        break;
                    }
                }
            }
            if !ok || !owned_set.contains(&r_end) {
                continue;
            }
            // Every register in `owned_set` must have ZERO uses outside `(oi+1)..=wi`!
            if owned_set.iter().all(|r| total_uses[r.0] == internal_uses.get(r).copied().unwrap_or(0)) {
                result.insert((bi, oi));
            }
        }
    }
    result
}

/// P0-6: Check the 5 escape barriers on natural loop `h` to determine whether all 8 arenas
/// (`binaries, texts, vecs, maps, term_nodes, jsons, map_strings, heap_cells/host_cells`) and
/// `ctx.heap_bytes` can be safely rewound at the loop back-edges of `h`.
#[allow(clippy::too_many_arguments)]
fn loop_qualifies_for_arena8_rewind(
    func: &Function,
    h: usize,
    rpo_pos: &[usize],
    all_preds: &[Vec<usize>],
    block_phis: &[Vec<(Reg, Vec<(MirBlock, Reg)>)>],
    vector_plan: Option<&VectorPlan>,
    functions: &HashMap<&str, &Function>,
    scratch_vec_blocks: &[usize],
) -> bool {
    // 1. Reconstruct natural loop body from all back-edges `bi -> h` (`rpo_pos[bi] >= rpo_pos[h]`).
    let mut loop_blocks = std::collections::HashSet::new();
    loop_blocks.insert(h);
    let mut stack = Vec::new();
    for &p in &all_preds[h] {
        if rpo_pos[p] != usize::MAX && rpo_pos[p] >= rpo_pos[h] && loop_blocks.insert(p) {
            stack.push(p);
        }
    }
    if stack.is_empty() {
        return false;
    }
    while let Some(cur) = stack.pop() {
        for &p in &all_preds[cur] {
            if rpo_pos[p] != usize::MAX && loop_blocks.insert(p) {
                stack.push(p);
            }
        }
    }
    // Verify `h` dominates every block `b != h` in `loop_blocks`.
    for &b in &loop_blocks {
        if b == h {
            continue;
        }
        if all_preds[b].iter().any(|&p| rpo_pos[p] != usize::MAX && !loop_blocks.contains(&p)) {
            return false;
        }
    }
    if scratch_vec_blocks.iter().any(|b| loop_blocks.contains(b)) {
        return false;
    }

    // Barrier 1: Loop header Phis carrying arena handles must be strictly loop-invariant.
    let phis_safe = block_phis[h].iter().all(|(d, srcs)| {
        is_pure_scalar_loop_shape(&func.kinds[d.0])
            || srcs.iter().all(|&(pred, src)| !loop_blocks.contains(&pred.0) || src == *d)
    });
    if !phis_safe {
        return false;
    }

    // Collect `outer_derived`: all registers defined outside `loop_blocks` (plus invariant Phis of `h`),
    // closed under projections/aliases so Barrier 2 catches any mutation of an outer container or child handle!
    let mut outer_derived = std::collections::HashSet::new();
    for &p in &func.parameters {
        if !is_pure_scalar_loop_shape(&func.kinds[p.0]) {
            outer_derived.insert(p);
        }
    }
    for (bi, blk) in func.blocks.iter().enumerate() {
        if !loop_blocks.contains(&bi) {
            for op in &blk.operations {
                for d in celc_mir::nested::defined_register_iter(op) {
                    if !is_pure_scalar_loop_shape(&func.kinds[d.0]) {
                        outer_derived.insert(d);
                    }
                }
            }
        }
    }
    for (d, _) in &block_phis[h] {
        if !is_pure_scalar_loop_shape(&func.kinds[d.0]) {
            outer_derived.insert(*d);
        }
    }
    let mut changed = true;
    while changed {
        changed = false;
        for &b in &loop_blocks {
            for op in &func.blocks[b].operations {
                match op {
                    Op::Phi { dest, sources }
                        if !is_pure_scalar_loop_shape(&func.kinds[dest.0])
                            && sources.iter().any(|(_, s)| outer_derived.contains(s)) =>
                    {
                        if outer_derived.insert(*dest) {
                            changed = true;
                        }
                    }
                    Op::Field { dest, source, .. }
                    | Op::Extract { dest, source, .. }
                    | Op::Index { dest, source, .. }
                    | Op::MapGet { dest, source, .. }
                    | Op::Slice { dest, source, .. }
                        if !is_pure_scalar_loop_shape(&func.kinds[dest.0])
                            && outer_derived.contains(source)
                            && outer_derived.insert(*dest) =>
                    {
                        changed = true;
                    }
                    _ => {}
                }
            }
        }
    }

    // Also verify no value defined INSIDE `loop_blocks` carrying an arena handle is used OUTSIDE `loop_blocks`
    // ONLY on paths that survived a back-edge? Wait: an exit edge `b_in -> b_out` does NOT run `rewind8`
    // (because `rewind8` runs strictly on back-edges `bi -> h`!), AND `h` dominates `loop_blocks`, so any SSA
    // register defined inside `loop_blocks` used on `b_out` was defined in the FINAL iteration (after the last back-edge)!
    // Wait: what if `b_in` defines `r_inner` BEFORE an inner nested loop or branch, and `r_inner` is live across `bi -> h`?
    // By SSA dominance, `bi -> h` enters `h`, and `h` dominates `b_in`, so `r_inner` CANNOT dominate `h` unless `r_inner`
    // is a `Phi` of `h` (already checked by Barrier 1!).

    let mut has_arena_alloc = false;
    for &b in &loop_blocks {
        for (oi, op) in func.blocks[b].operations.iter().enumerate() {
            match op {
                // Barrier 2: No mutating op on any `outer_derived` container!
                Op::VecPush { source, .. }
                | Op::WithIndex { source, .. }
                | Op::VecInsert { source, .. }
                | Op::VecRemove { source, .. }
                | Op::VecPop { source, .. }
                | Op::VecClear { source, .. }
                | Op::VecReverse { source, .. }
                | Op::VecExtend { source, .. }
                | Op::VecReserve { source, .. }
                | Op::VecTruncate { source, .. }
                | Op::VecSwap { source, .. }
                | Op::MapPut { source, .. }
                | Op::MapRemove { source, .. }
                | Op::TextSplice { source, .. }
                | Op::TextTruncate { source, .. }
                | Op::BinaryPush { source, .. } => {
                    if outer_derived.contains(source) {
                        return false;
                    }
                    has_arena_alloc = true;
                }
                Op::BinaryConcat { left, .. } => {
                    if outer_derived.contains(left) && vector_plan.is_some_and(|p| p.moves_update_source(b, oi)) {
                        return false;
                    }
                    has_arena_alloc = true;
                }
                Op::TextConcat { left, .. } => {
                    if outer_derived.contains(left) && vector_plan.is_some_and(|p| p.moves_update_source(b, oi)) {
                        return false;
                    }
                    has_arena_alloc = true;
                }
                Op::VecNew { .. }
                | Op::VecFrom { .. }
                | Op::VecClone { .. }
                | Op::MapNew { .. }
                | Op::BinaryNew { .. }
                | Op::TextClone { .. }
                | Op::Array { .. }
                | Op::Slice { .. } => {
                    has_arena_alloc = true;
                }
                Op::Clone { dest, .. } if !is_pure_scalar_loop_shape(&func.kinds[dest.0]) => {
                    has_arena_alloc = true;
                }
                // Barriers 3, 4, 5: Calls inside loop body
                Op::Call { name, args, dest } => {
                    if super::codecs::operation(name).is_some()
                        || matches!(super::heap_cells::classify_heap_intrinsic(name), Some(super::heap_cells::HeapIntrinsic::HeapPack | super::heap_cells::HeapIntrinsic::HeapUnpack))
                        || super::host_call::direct_table_op(name).is_some()
                    {
                        if !is_pure_scalar_loop_shape(&func.kinds[dest.0]) {
                            has_arena_alloc = true;
                        }
                    } else if let Some(callee) = functions.get(name.as_str()) {
                        if !callee.captures.is_empty() {
                            return false;
                        }
                        // Ensure callee does not mutate any `outer_derived` argument or invoke unknown host calls.
                        for (idx, a) in args.iter().enumerate() {
                            if outer_derived.contains(a) && !is_readonly_param(callee, idx) {
                                return false;
                            }
                        }
                        let callee_clean = callee.blocks.iter().all(|cb| {
                            cb.operations.iter().all(|cop| match cop {
                                Op::Call { name: cn, .. } | Op::CallUnit { name: cn, .. } => {
                                    super::codecs::operation(cn).is_some()
                                        || matches!(super::heap_cells::classify_heap_intrinsic(cn), Some(super::heap_cells::HeapIntrinsic::HeapPack | super::heap_cells::HeapIntrinsic::HeapUnpack))
                                        || super::host_call::direct_table_op(cn).is_some()
                                }
                                _ => true,
                            })
                        });
                        if !callee_clean {
                            return false;
                        }
                        has_arena_alloc = true;
                    } else {
                        return false;
                    }
                }
                Op::CallUnit { name, .. } => {
                    if super::codecs::operation(name).is_some()
                        || super::host_call::direct_table_op(name).is_some()
                    {
                        // byte/print ops never hold arena indices
                    } else {
                        return false;
                    }
                }
                _ => {}
            }
        }
    }
    has_arena_alloc
}

fn is_pure_scalar_loop_shape(shape: &ValueShape) -> bool {
    matches!(
        shape,
        ValueShape::U64
            | ValueShape::I64
            | ValueShape::Bool
            | ValueShape::Float(_)
            | ValueShape::Narrow(_)
            | ValueShape::Atom
            | ValueShape::Wide(_)
    )
}

fn can_rewind_heap_cells(func: &Function, functions: &HashMap<&str, &Function>) -> bool {
    if !func.captures.is_empty()
        || func.signature.result.as_ref().is_some_and(shape_contains_binary)
    {
        return false;
    }
    let mut visited = std::collections::HashSet::new();
    let mut stack = vec![func];
    let mut uses_heap_pack = false;
    while let Some(f) = stack.pop() {
        if !visited.insert(f.name.as_str()) {
            continue;
        }
        for block in &f.blocks {
            match &block.exit {
                Some(
                    Exit::Return(_)
                    | Exit::ReturnUnit
                    | Exit::Jump(_)
                    | Exit::Branch { .. }
                    | Exit::Trap,
                ) => {}
                _ => return false,
            }
            for op in &block.operations {
                if let Op::Call { name, args, .. } | Op::CallUnit { name, args } = op {
                    match classify_heap_intrinsic(name) {
                        Some(HeapIntrinsic::HeapPack | HeapIntrinsic::OwnedPack) => {
                            uses_heap_pack = true;
                        }
                        Some(HeapIntrinsic::HeapUnpack | HeapIntrinsic::OwnedUnpack) => {}
                        None => {
                            if print_builtin_kind(name).is_some()
                                || super::codecs::operation(name).is_some()
                                || super::host_call::recognizes(name)
                            {
                                if args.iter().any(|a| shape_contains_binary(&f.kinds[a.0])) {
                                    return false;
                                }
                            } else if let Some(&callee) = functions.get(name.as_str()) {
                                stack.push(callee);
                            } else {
                                return false;
                            }
                        }
                    }
                }
            }
        }
    }
    uses_heap_pack
}

/// Detects `PdictGet` / `TableGet` calls whose `Result<Option<Binary>, String>` flows
/// exclusively through `Ok -> opt -> Some -> bin -> BinaryUnpackU64(bin, little_const)`.
/// Returns `(get_dest_reg -> (bin_reg, little_u8), unpack_dest_reg -> bin_reg)`.
pub(super) fn find_fused_get_len(
    func: &Function,
) -> (
    std::collections::HashSet<usize>,
    std::collections::HashSet<usize>,
) {
    use super::host_call::DirectTableOp;
    let n = func.kinds.len();
    let mut ok_extract: Vec<Option<usize>> = vec![None; n];
    let mut ok_extract_bad: Vec<bool> = vec![false; n];
    let mut some_extract: Vec<Option<usize>> = vec![None; n];
    let mut some_extract_bad: Vec<bool> = vec![false; n];
    let mut bin_has_len: Vec<bool> = vec![false; n];
    let mut bin_bad: Vec<bool> = vec![false; n];
    let mut get_sites: Vec<usize> = Vec::new();

    for block in &func.blocks {
        for op in &block.operations {
            if let Op::Call { dest, name, .. } = op {
                if matches!(
                    super::host_call::direct_table_op(name),
                    Some(DirectTableOp::TableGet { .. } | DirectTableOp::PtermGet)
                ) {
                    get_sites.push(dest.0);
                }
            }
            match op {
                Op::Test { .. } => {}
                Op::Call { name, args, .. }
                    if args.len() == 1 && {
                        let b = name.strip_prefix("__cel_mono_").unwrap_or(name);
                        b.strip_prefix("std_option::")
                            .or_else(|| b.strip_prefix("std_option__"))
                            .or_else(|| b.strip_prefix("__cel_mod_3_std_6_option__"))
                            .is_some_and(|of| {
                                of == "is_some"
                                    || of.starts_with("is_some<")
                                    || of.starts_with("is_some__")
                                    || of == "is_none"
                                    || of.starts_with("is_none<")
                                    || of.starts_with("is_none__")
                            })
                    } =>
                {
                    ok_extract_bad[args[0].0] = true;
                    bin_bad[args[0].0] = true;
                }
                Op::Extract { dest, source, variant } => {
                    let is_ok = matches!(variant, celc_mir::sum_layout::SumVariant::Ok);
                    let is_err = matches!(variant, celc_mir::sum_layout::SumVariant::Err);
                    let is_some = matches!(variant, celc_mir::sum_layout::SumVariant::Some);
                    if is_ok {
                        if ok_extract[source.0].is_some() { ok_extract_bad[source.0] = true; }
                        else { ok_extract[source.0] = Some(dest.0); }
                    } else if !is_err {
                        ok_extract_bad[source.0] = true;
                    }
                    if is_some {
                        if some_extract[source.0].is_some() { some_extract_bad[source.0] = true; }
                        else { some_extract[source.0] = Some(dest.0); }
                    } else {
                        some_extract_bad[source.0] = true;
                    }
                    bin_bad[source.0] = true;
                }
                Op::Len { source, .. } if func.kinds[source.0] == ValueShape::Binary => {
                    bin_has_len[source.0] = true;
                    ok_extract_bad[source.0] = true;
                    some_extract_bad[source.0] = true;
                }
                _ => {
                    for r in celc_mir::nested::operand_iter(op) {
                        ok_extract_bad[r.0] = true;
                        some_extract_bad[r.0] = true;
                        bin_bad[r.0] = true;
                    }
                }
            }
        }
        match &block.exit {
            Some(Exit::Return(r)) | Some(Exit::Branch { condition: r, .. }) => {
                ok_extract_bad[r.0] = true;
                some_extract_bad[r.0] = true;
                bin_bad[r.0] = true;
            }
            Some(Exit::ReturnCaptured { reply, values }) => {
                for r in reply.iter().chain(values) {
                    ok_extract_bad[r.0] = true;
                    some_extract_bad[r.0] = true;
                    bin_bad[r.0] = true;
                }
            }
            _ => {}
        }
    }

    let mut get_set = std::collections::HashSet::new();
    let mut bin_set = std::collections::HashSet::new();
    for res_r in get_sites {
        if ok_extract_bad[res_r] { continue; }
        let Some(opt_r) = ok_extract[res_r] else { continue };
        if some_extract_bad[opt_r] { continue; }
        match some_extract[opt_r] {
            None => {
                // Only tested for Some/None existence (e.g. `option:is_some(get(...)?)`).
                get_set.insert(res_r);
            }
            Some(bin_r) => {
                if bin_bad[bin_r] || !bin_has_len[bin_r] { continue; }
                get_set.insert(res_r);
                bin_set.insert(bin_r);
            }
        }
    }
    (get_set, bin_set)
}

fn find_fused_get_unpack_u64(
    func: &Function,
) -> (
    std::collections::HashMap<usize, (usize, u8)>,
    std::collections::HashMap<usize, usize>,
    std::collections::HashSet<usize>,
) {
    use super::host_call::DirectTableOp;
    let n = func.kinds.len();
    // Collect integer constants (for `little` argument of BinaryUnpackU64) and binary clones.
    let mut c_int: Vec<Option<u64>> = vec![None; n];
    let mut clone_src: Vec<Option<usize>> = vec![None; n];
    let mut bin_clones: Vec<Vec<usize>> = vec![Vec::new(); n];
    for block in &func.blocks {
        for op in &block.operations {
            match op {
                Op::Const { dest, value } => match value {
                    super::Value::I64(v) => c_int[dest.0] = Some(*v as u64),
                    super::Value::U64(v) => c_int[dest.0] = Some(*v),
                    super::Value::Bool(b) => c_int[dest.0] = Some(u64::from(*b)),
                    _ => {}
                },
                Op::Clone { dest, source } if func.kinds[source.0] == ValueShape::Binary => {
                    clone_src[dest.0] = Some(source.0);
                    bin_clones[source.0].push(dest.0);
                }
                _ => {}
            }
        }
    }
    // Track specific extract/len/clone/unpack chains.
    let mut ok_extract: Vec<Option<usize>> = vec![None; n];
    let mut ok_extract_bad: Vec<bool> = vec![false; n];
    let mut some_extract: Vec<Option<usize>> = vec![None; n];
    let mut some_extract_bad: Vec<bool> = vec![false; n];
    let mut bin_unpack: Vec<Option<(usize, u8)>> = vec![None; n]; // bin_reg -> (unpack_dest, little)
    let mut valid_clone: Vec<bool> = vec![false; n];
    let mut bin_bad: Vec<bool> = vec![false; n];
    let mut get_sites: Vec<usize> = Vec::new();

    for block in &func.blocks {
        for op in &block.operations {
            if let Op::Call { dest, name, .. } = op {
                if matches!(
                    super::host_call::direct_table_op(name),
                    Some(DirectTableOp::PdictGet | DirectTableOp::PtermGet | DirectTableOp::TableGet { .. } | DirectTableOp::CacheGet)
                ) {
                    get_sites.push(dest.0);
                }
            }
            match op {
                Op::Test { .. } => {}
                Op::Extract { dest, source, variant } => {
                    let is_ok = matches!(variant, celc_mir::sum_layout::SumVariant::Ok);
                    let is_err = matches!(variant, celc_mir::sum_layout::SumVariant::Err);
                    let is_some = matches!(variant, celc_mir::sum_layout::SumVariant::Some);
                    if is_ok {
                        if ok_extract[source.0].is_some() {
                            ok_extract_bad[source.0] = true;
                        } else {
                            ok_extract[source.0] = Some(dest.0);
                        }
                    } else if !is_err {
                        ok_extract_bad[source.0] = true;
                    }
                    if is_some {
                        if some_extract[source.0].is_some() {
                            some_extract_bad[source.0] = true;
                        } else {
                            some_extract[source.0] = Some(dest.0);
                        }
                    } else {
                        some_extract_bad[source.0] = true;
                    }
                    bin_bad[source.0] = true;
                }
                Op::Len { source, .. } if func.kinds[source.0] == ValueShape::Binary => {
                    ok_extract_bad[source.0] = true;
                    some_extract_bad[source.0] = true;
                }
                Op::Clone { source, .. } if func.kinds[source.0] == ValueShape::Binary => {
                    ok_extract_bad[source.0] = true;
                    some_extract_bad[source.0] = true;
                }
                Op::Call { dest, name, args }
                    if args.len() == 2
                        && matches!(
                            super::codecs::operation(name),
                            Some(super::codecs::Codec::Value(
                                celc_parser::value_builtins::ValueBuiltin::BinaryUnpackU64
                            ))
                        ) =>
                {
                    let arg_r = args[0].0;
                    let root = clone_src[arg_r].unwrap_or(arg_r);
                    if let Some(lv) = c_int[args[1].0] {
                        if bin_unpack[root].is_some() {
                            bin_bad[root] = true;
                        } else {
                            bin_unpack[root] = Some((dest.0, u8::from(lv != 0)));
                            if arg_r != root {
                                valid_clone[arg_r] = true;
                            }
                        }
                    } else {
                        bin_bad[root] = true;
                    }
                    ok_extract_bad[arg_r] = true;
                    some_extract_bad[arg_r] = true;
                }
                _ => {
                    for r in celc_mir::nested::operand_iter(op) {
                        ok_extract_bad[r.0] = true;
                        some_extract_bad[r.0] = true;
                        bin_bad[r.0] = true;
                    }
                }
            }
        }
        match &block.exit {
            Some(Exit::Return(r)) | Some(Exit::Branch { condition: r, .. }) => {
                ok_extract_bad[r.0] = true;
                some_extract_bad[r.0] = true;
                bin_bad[r.0] = true;
            }
            Some(Exit::ReturnCaptured { reply, values }) => {
                for r in reply.iter().chain(values) {
                    ok_extract_bad[r.0] = true;
                    some_extract_bad[r.0] = true;
                    bin_bad[r.0] = true;
                }
            }
            _ => {}
        }
    }

    let mut get_map = std::collections::HashMap::new();
    let mut unpack_map = std::collections::HashMap::new();
    let mut unpack_clones = std::collections::HashSet::new();
    for res_r in get_sites {
        if ok_extract_bad[res_r] {
            continue;
        }
        let Some(opt_r) = ok_extract[res_r] else { continue };
        if some_extract_bad[opt_r] {
            continue;
        }
        let Some(bin_r) = some_extract[opt_r] else { continue };
        if bin_bad[bin_r] {
            continue;
        }
        let Some((unpack_dest, little)) = bin_unpack[bin_r] else { continue };
        if bin_clones[bin_r].iter().any(|&c| bin_bad[c] || !valid_clone[c]) {
            continue;
        }
        get_map.insert(res_r, (bin_r, little));
        unpack_map.insert(unpack_dest, bin_r);
        unpack_clones.extend(bin_clones[bin_r].iter().copied());
    }
    (get_map, unpack_map, unpack_clones)
}


struct FusedOrderedWalkPlan {
    call_map: std::collections::HashMap<usize, (usize, u8)>,
    len_map: std::collections::HashMap<usize, usize>,
    unpack_map: std::collections::HashMap<usize, usize>,
    clones: std::collections::HashSet<usize>,
    reuse_key_calls: std::collections::HashSet<usize>,
    group_count: usize,
}

fn find_fused_ordered_walk_u64(func: &Function) -> FusedOrderedWalkPlan {
    use super::host_call::DirectTableOp;
    let n = func.kinds.len();
    let mut c_int: Vec<Option<u64>> = vec![None; n];
    let mut clone_src: Vec<Option<usize>> = vec![None; n];
    let mut bin_clones: Vec<Vec<usize>> = vec![Vec::new(); n];
    let mut walk_sites: std::collections::HashSet<usize> = std::collections::HashSet::new();
    let mut walk_key_arg: Vec<Option<usize>> = vec![None; n];
    for block in &func.blocks {
        for op in &block.operations {
            match op {
                Op::Const { dest, value } => match value {
                    super::Value::I64(v) => c_int[dest.0] = Some(*v as u64),
                    super::Value::U64(v) => c_int[dest.0] = Some(*v),
                    super::Value::Bool(b) => c_int[dest.0] = Some(u64::from(*b)),
                    _ => {}
                },
                Op::Clone { dest, source } if func.kinds[source.0] == ValueShape::Binary => {
                    clone_src[dest.0] = Some(source.0);
                    bin_clones[source.0].push(dest.0);
                }
                Op::Call { dest, name, args }
                    if matches!(
                        super::host_call::direct_table_op(name),
                        Some(DirectTableOp::OrderedFirst | DirectTableOp::OrderedLast | DirectTableOp::OrderedNext | DirectTableOp::OrderedPrev)
                    ) =>
                {
                    walk_sites.insert(dest.0);
                    if matches!(
                        super::host_call::direct_table_op(name),
                        Some(DirectTableOp::OrderedNext | DirectTableOp::OrderedPrev)
                    ) && args.len() >= 2
                    {
                        walk_key_arg[dest.0] = Some(args[1].0);
                    }
                }
                _ => {}
            }
        }
    }
    if walk_sites.is_empty() {
        return FusedOrderedWalkPlan {
            call_map: Default::default(),
            len_map: Default::default(),
            unpack_map: Default::default(),
            clones: Default::default(),
            reuse_key_calls: Default::default(),
            group_count: 0,
        };
    }

    let mut ok_extract: Vec<Option<usize>> = vec![None; n];
    let mut ok_extract_bad: Vec<bool> = vec![false; n];
    let mut opt_producer: Vec<Option<usize>> = vec![None; n];
    let mut opt_phi_target: Vec<Option<usize>> = vec![None; n];
    let mut opt_phi_bad: Vec<bool> = vec![false; n];
    let mut phi_sources: Vec<Option<Vec<usize>>> = vec![None; n];
    let mut some_extract: Vec<Option<usize>> = vec![None; n];
    let mut some_extract_bad: Vec<bool> = vec![false; n];
    let mut field0_extract: Vec<Option<usize>> = vec![None; n];
    let mut field0_multi: Vec<bool> = vec![false; n];
    let mut reg_use_count: Vec<u32> = vec![0; n];
    let mut field1_extract: Vec<Option<usize>> = vec![None; n];
    let mut pair_bad: Vec<bool> = vec![false; n];
    let mut bin_unpack: Vec<Option<(usize, u8)>> = vec![None; n];
    let mut valid_clone: Vec<bool> = vec![false; n];
    let mut bin_bad: Vec<bool> = vec![false; n];

    for block in &func.blocks {
        for op in &block.operations {
            for r in celc_mir::nested::operand_iter(op) {
                reg_use_count[r.0] = reg_use_count[r.0].saturating_add(1);
            }
            match op {
                Op::Test { .. } => {}
                Op::Phi { dest, sources } => {
                    let mut srcs = Vec::with_capacity(sources.len());
                    for &(_, s) in sources {
                        srcs.push(s.0);
                        if opt_phi_target[s.0].is_some() {
                            opt_phi_bad[s.0] = true;
                        } else {
                            opt_phi_target[s.0] = Some(dest.0);
                        }
                        ok_extract_bad[s.0] = true;
                        some_extract_bad[s.0] = true;
                        pair_bad[s.0] = true;
                        bin_bad[s.0] = true;
                    }
                    phi_sources[dest.0] = Some(srcs);
                }
                Op::Extract { dest, source, variant } => {
                    match variant {
                        celc_mir::sum_layout::SumVariant::Ok => {
                            if ok_extract[source.0].is_some() {
                                ok_extract_bad[source.0] = true;
                            } else {
                                ok_extract[source.0] = Some(dest.0);
                                opt_producer[dest.0] = Some(source.0);
                            }
                            some_extract_bad[source.0] = true;
                            opt_phi_bad[source.0] = true;
                            pair_bad[source.0] = true;
                            bin_bad[source.0] = true;
                        }
                        celc_mir::sum_layout::SumVariant::Err => {
                            some_extract_bad[source.0] = true;
                            opt_phi_bad[source.0] = true;
                            pair_bad[source.0] = true;
                            bin_bad[source.0] = true;
                        }
                        celc_mir::sum_layout::SumVariant::Some => {
                            if some_extract[source.0].is_some() {
                                some_extract_bad[source.0] = true;
                            } else {
                                some_extract[source.0] = Some(dest.0);
                            }
                            ok_extract_bad[source.0] = true;
                            opt_phi_bad[source.0] = true;
                            pair_bad[source.0] = true;
                            bin_bad[source.0] = true;
                        }
                        _ => {
                            ok_extract_bad[source.0] = true;
                            some_extract_bad[source.0] = true;
                            opt_phi_bad[source.0] = true;
                            pair_bad[source.0] = true;
                            bin_bad[source.0] = true;
                        }
                    }
                }
                Op::Field { dest, source, index } => {
                    if *index == 1 {
                        if field1_extract[source.0].is_some() {
                            pair_bad[source.0] = true;
                        } else {
                            field1_extract[source.0] = Some(dest.0);
                        }
                    } else if *index == 0 {
                        if field0_extract[source.0].is_some() {
                            field0_multi[source.0] = true;
                        } else {
                            field0_extract[source.0] = Some(dest.0);
                        }
                    } else {
                        pair_bad[source.0] = true;
                    }
                    ok_extract_bad[source.0] = true;
                    some_extract_bad[source.0] = true;
                    opt_phi_bad[source.0] = true;
                    bin_bad[source.0] = true;
                }
                Op::Len { source, .. } if func.kinds[source.0] == ValueShape::Binary => {
                    ok_extract_bad[source.0] = true;
                    some_extract_bad[source.0] = true;
                    opt_phi_bad[source.0] = true;
                    pair_bad[source.0] = true;
                }
                Op::Clone { source, .. } if func.kinds[source.0] == ValueShape::Binary => {
                    ok_extract_bad[source.0] = true;
                    some_extract_bad[source.0] = true;
                    opt_phi_bad[source.0] = true;
                    pair_bad[source.0] = true;
                }
                Op::Call { dest, name, args }
                    if args.len() == 2
                        && matches!(
                            super::codecs::operation(name),
                            Some(super::codecs::Codec::Value(
                                celc_parser::value_builtins::ValueBuiltin::BinaryUnpackU64
                            ))
                        ) =>
                {
                    let arg_r = args[0].0;
                    let root = clone_src[arg_r].unwrap_or(arg_r);
                    if let Some(lv) = c_int[args[1].0] {
                        if bin_unpack[root].is_some() {
                            bin_bad[root] = true;
                        } else {
                            bin_unpack[root] = Some((dest.0, u8::from(lv != 0)));
                            if arg_r != root {
                                valid_clone[arg_r] = true;
                            }
                        }
                    } else {
                        bin_bad[root] = true;
                    }
                    ok_extract_bad[arg_r] = true;
                    some_extract_bad[arg_r] = true;
                    opt_phi_bad[arg_r] = true;
                    pair_bad[arg_r] = true;
                }
                _ => {
                    for r in celc_mir::nested::operand_iter(op) {
                        ok_extract_bad[r.0] = true;
                        some_extract_bad[r.0] = true;
                        opt_phi_bad[r.0] = true;
                        pair_bad[r.0] = true;
                        bin_bad[r.0] = true;
                    }
                }
            }
        }
        match &block.exit {
            Some(Exit::Return(r)) | Some(Exit::Branch { condition: r, .. }) => {
                reg_use_count[r.0] = reg_use_count[r.0].saturating_add(1);
                ok_extract_bad[r.0] = true;
                some_extract_bad[r.0] = true;
                opt_phi_bad[r.0] = true;
                pair_bad[r.0] = true;
                bin_bad[r.0] = true;
            }
            Some(Exit::ReturnCaptured { reply, values }) => {
                for r in reply.iter().chain(values) {
                    reg_use_count[r.0] = reg_use_count[r.0].saturating_add(1);
                    ok_extract_bad[r.0] = true;
                    some_extract_bad[r.0] = true;
                    opt_phi_bad[r.0] = true;
                    pair_bad[r.0] = true;
                    bin_bad[r.0] = true;
                }
            }
            _ => {}
        }
    }

    let mut plan = FusedOrderedWalkPlan {
        call_map: std::collections::HashMap::new(),
        len_map: std::collections::HashMap::new(),
        unpack_map: std::collections::HashMap::new(),
        clones: std::collections::HashSet::new(),
        reuse_key_calls: std::collections::HashSet::new(),
        group_count: 0,
    };

    for opt_r in 0..n {
        if some_extract_bad[opt_r] {
            continue;
        }
        let Some(pair_r) = some_extract[opt_r] else { continue };
        if pair_bad[pair_r] {
            continue;
        }
        let Some(val_r) = field1_extract[pair_r] else { continue };
        if func.kinds[val_r] != ValueShape::Binary || bin_bad[val_r] {
            continue;
        }
        let Some((unpack_dest, little)) = bin_unpack[val_r] else { continue };
        if bin_clones[val_r].iter().any(|&c| bin_bad[c] || !valid_clone[c]) {
            continue;
        }
        let producers: Vec<usize> = if let Some(srcs) = &phi_sources[opt_r] {
            if srcs.is_empty() {
                continue;
            }
            let mut ps = Vec::with_capacity(srcs.len());
            let mut ok = true;
            for &s in srcs {
                if opt_phi_bad[s] {
                    ok = false;
                    break;
                }
                let Some(res_r) = opt_producer[s] else { ok = false; break };
                if !walk_sites.contains(&res_r) || ok_extract_bad[res_r] {
                    ok = false;
                    break;
                }
                ps.push(res_r);
            }
            if !ok {
                continue;
            }
            ps
        } else {
            let Some(res_r) = opt_producer[opt_r] else { continue };
            if !walk_sites.contains(&res_r) || ok_extract_bad[res_r] {
                continue;
            }
            vec![res_r]
        };

        if producers.iter().any(|p| plan.call_map.contains_key(p)) {
            continue;
        }
        let group_idx = plan.group_count;
        plan.group_count += 1;
        let reusable_key = if !field0_multi[pair_r] {
            field0_extract[pair_r]
                .filter(|&kr| func.kinds[kr] == ValueShape::Binary && reg_use_count[kr] == 1)
        } else {
            None
        };
        for res_r in producers {
            plan.call_map.insert(res_r, (group_idx, little));
            if let Some(kr) = reusable_key {
                if walk_key_arg[res_r] == Some(kr) {
                    plan.reuse_key_calls.insert(res_r);
                }
            }
        }
        plan.len_map.insert(val_r, group_idx);
        plan.unpack_map.insert(unpack_dest, group_idx);
        plan.clones.extend(bin_clones[val_r].iter().copied());
    }
    plan
}

fn find_dead_ok_results(func: &Function, live_regs: &[bool]) -> Vec<bool> {
    let mut dead_ok = vec![true; func.kinds.len()];
    for block in &func.blocks {
        for op in &block.operations {
            match op {
                Op::Test { .. } => {}
                Op::Extract { dest, source, variant } => {
                    if live_regs[dest.0]
                        && (matches!(variant, celc_mir::sum_layout::SumVariant::Ok)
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

fn find_divisibility_rems(
    func: &Function,
) -> (
    std::collections::HashSet<Reg>,
    HashMap<Reg, (Reg, u64, bool)>,
) {
    let n = func.kinds.len();
    let mut const_u64: Vec<Option<u64>> = vec![None; n];
    let mut use_count: Vec<u32> = vec![0; n];
    for block in &func.blocks {
        for op in &block.operations {
            if let Op::Const { dest, value: celc_mir::sum_layout::Value::U64(v) } = op {
                const_u64[dest.0] = Some(*v);
            }
            for r in celc_mir::nested::operand_iter(op) {
                use_count[r.0] = use_count[r.0].saturating_add(1);
            }
        }
        match &block.exit {
            Some(Exit::Return(r)) | Some(Exit::Branch { condition: r, .. }) => {
                use_count[r.0] = use_count[r.0].saturating_add(1);
            }
            Some(Exit::ReturnCaptured { reply, values }) => {
                for r in reply.iter().chain(values) {
                    use_count[r.0] = use_count[r.0].saturating_add(1);
                }
            }
            _ => {}
        }
    }
    let mut rems: HashMap<Reg, (Reg, u64)> = HashMap::new();
    for block in &func.blocks {
        for op in &block.operations {
            if let Op::Binary {
                dest,
                op: celc_mir::nested::Binary::Remainder,
                left,
                right,
            } = op
            {
                if func.kinds[dest.0] == ValueShape::U64 && use_count[dest.0] == 1 {
                    if let Some(d) = const_u64[right.0] {
                        if d > 1 && !d.is_power_of_two() {
                            rems.insert(*dest, (*left, d));
                        }
                    }
                }
            }
        }
    }
    if rems.is_empty() {
        return (std::collections::HashSet::new(), HashMap::new());
    }
    let mut skip_rems = std::collections::HashSet::new();
    let mut div_cmps = HashMap::new();
    for block in &func.blocks {
        for op in &block.operations {
            let (dest, left, right, invert) = match op {
                Op::Equal { dest, left, right } => (*dest, *left, *right, false),
                Op::Binary {
                    dest,
                    op: celc_mir::nested::Binary::NotEqual,
                    left,
                    right,
                } => (*dest, *left, *right, true),
                _ => continue,
            };
            if let Some(&(x, d)) = rems.get(&left) {
                if const_u64[right.0] == Some(0) {
                    skip_rems.insert(left);
                    div_cmps.insert(dest, (x, d, invert));
                }
            } else if let Some(&(x, d)) = rems.get(&right) {
                if const_u64[left.0] == Some(0) {
                    skip_rems.insert(right);
                    div_cmps.insert(dest, (x, d, invert));
                }
            }
        }
    }
    (skip_rems, div_cmps)
}

fn find_guarded_binary_u16_le_loads(
    func: &Function,
    guarded: &HashMap<Reg, Reg>,
) -> (std::collections::HashSet<Reg>, HashMap<Reg, (Reg, u64)>) {
    if guarded.is_empty() {
        return (std::collections::HashSet::new(), HashMap::new());
    }
    let n = func.kinds.len();
    let mut const_u64: Vec<Option<u64>> = vec![None; n];
    let mut use_count: Vec<u32> = vec![0; n];
    for block in &func.blocks {
        for op in &block.operations {
            match op {
                Op::Const { dest, value: celc_mir::sum_layout::Value::U64(v) } => {
                    const_u64[dest.0] = Some(*v);
                }
                Op::Const { dest, value: celc_mir::sum_layout::Value::I64(v) } if *v >= 0 => {
                    const_u64[dest.0] = Some(*v as u64);
                }
                Op::Binary { dest, op: celc_mir::nested::Binary::Add, left, right } => {
                    if let (Some(a), Some(b)) = (const_u64[left.0], const_u64[right.0]) {
                        const_u64[dest.0] = a.checked_add(b);
                    }
                }
                _ => {}
            }
            for r in celc_mir::nested::operand_iter(op) {
                use_count[r.0] = use_count[r.0].saturating_add(1);
            }
        }
        match &block.exit {
            Some(Exit::Return(r)) | Some(Exit::Branch { condition: r, .. }) => {
                use_count[r.0] = use_count[r.0].saturating_add(1);
            }
            Some(Exit::ReturnCaptured { reply, values }) => {
                for r in reply.iter().chain(values) {
                    use_count[r.0] = use_count[r.0].saturating_add(1);
                }
            }
            _ => {}
        }
    }
    let mut idx_map: HashMap<Reg, (Reg, u64)> = HashMap::new();
    let mut shl_map: HashMap<Reg, (Reg, Reg, u64)> = HashMap::new();
    for block in &func.blocks {
        for op in &block.operations {
            match op {
                Op::Index { dest, source, index }
                    if func.kinds[source.0] == ValueShape::Binary
                        && guarded.contains_key(dest)
                        && use_count[dest.0] == 1 =>
                {
                    if let Some(k) = const_u64[index.0] {
                        if k <= i32::MAX as u64 {
                            idx_map.insert(*dest, (*source, k));
                        }
                    }
                }
                Op::Binary {
                    dest,
                    op: celc_mir::nested::Binary::Bits(celc_parser::bitwise::Bitwise::Left),
                    left,
                    right,
                } if use_count[dest.0] == 1 && const_u64[right.0] == Some(8) => {
                    if let Some(&(bin, k_hi)) = idx_map.get(left) {
                        shl_map.insert(*dest, (*left, bin, k_hi));
                    }
                }
                _ => {}
            }
        }
    }
    if shl_map.is_empty() {
        return (std::collections::HashSet::new(), HashMap::new());
    }
    let mut skip_ops = std::collections::HashSet::new();
    let mut u16_loads = HashMap::new();
    for block in &func.blocks {
        for op in &block.operations {
            if let Op::Binary {
                dest,
                op: celc_mir::nested::Binary::Bits(celc_parser::bitwise::Bitwise::Or),
                left,
                right,
            } = op
            {
                let matched = idx_map
                    .get(left)
                    .and_then(|&(b_lo, k_lo)| {
                        shl_map
                            .get(right)
                            .filter(|&&(_, b_hi, k_hi)| b_lo == b_hi && k_hi == k_lo + 1)
                            .map(|&(hi_idx, _, _)| (*left, hi_idx, *right, b_lo, k_lo))
                    })
                    .or_else(|| {
                        idx_map.get(right).and_then(|&(b_lo, k_lo)| {
                            shl_map
                                .get(left)
                                .filter(|&&(_, b_hi, k_hi)| b_lo == b_hi && k_hi == k_lo + 1)
                                .map(|&(hi_idx, _, _)| (*right, hi_idx, *left, b_lo, k_lo))
                        })
                    });
                if let Some((lo_idx, hi_idx, hi_shl, bin, k_lo)) = matched {
                    skip_ops.insert(lo_idx);
                    skip_ops.insert(hi_idx);
                    skip_ops.insert(hi_shl);
                    u16_loads.insert(*dest, (bin, k_lo));
                }
            }
        }
    }
    (skip_ops, u16_loads)
}

fn inline_match_leaf_packed_safe(f: &Function) -> bool {
    if !inline_match_leaf(f) {
        return false;
    }
    if f.signature.result == Some(ValueShape::Binary) {
        return false;
    }
    for block in &f.blocks {
        match &block.exit {
            Some(Exit::Return(r)) if f.kinds[r.0] == ValueShape::Binary => return false,
            Some(Exit::ReturnCaptured { reply, values })
                if reply.iter().chain(values).any(|r| f.kinds[r.0] == ValueShape::Binary) =>
            {
                return false;
            }
            _ => {}
        }
        for op in &block.operations {
            match op {
                Op::Len { source, .. }
                | Op::Index { source, .. }
                | Op::Slice { source, .. }
                    if f.kinds[source.0] == ValueShape::Binary => {}
                _ => {
                    if celc_mir::nested::operand_iter(op)
                        .any(|r| f.kinds[r.0] == ValueShape::Binary)
                    {
                        return false;
                    }
                }
            }
        }
    }
    true
}

fn find_ephemeral_packed_binaries(
    func: &Function,
    functions: &HashMap<&str, &Function>,
    callees: &HashMap<String, FuncRef>,
    copies: &HashMap<(usize, usize), std::collections::HashSet<Reg>>,
    rpo_order: &[usize],
    inline_budget: usize,
) -> std::collections::HashSet<Reg> {
    let mut total_inline_cost = 0usize;
    let mut candidates = std::collections::HashSet::new();
    let mut def_counts = vec![0u32; func.kinds.len()];
    let mut def_block = vec![usize::MAX; func.kinds.len()];
    for &p in &func.parameters {
        def_counts[p.0] += 2;
    }
    let mut rpo_pos = vec![usize::MAX; func.blocks.len()];
    for (pos, &bi) in rpo_order.iter().enumerate() {
        rpo_pos[bi] = pos;
    }
    for (bi, block) in func.blocks.iter().enumerate() {
        for op in &block.operations {
            for d in celc_mir::nested::defined_register_iter(op) {
                def_counts[d.0] = def_counts[d.0].saturating_add(1);
                def_block[d.0] = bi;
            }
            if let Op::Call { dest, name, .. } = op {
                if callees.contains_key(name) {
                    if let Some(leaf) = functions.get(name.as_str()) {
                        if let Some(cost) = inline_leaf_cost(leaf, functions) {
                            total_inline_cost = total_inline_cost.saturating_add(cost);
                        }
                        if inline_binary_constructor_leaf(leaf)
                            && func.kinds[dest.0] == ValueShape::Binary
                        {
                            candidates.insert(*dest);
                        }
                    }
                }
            } else if let Op::Const {
                dest,
                value: celc_mir::sum_layout::Value::Bytes(bytes),
            } = op
            {
                if bytes.len() <= 8 && func.kinds[dest.0] == ValueShape::Binary {
                    candidates.insert(*dest);
                }
            }
        }
    }
    if candidates.is_empty() || total_inline_cost > inline_budget {
        return std::collections::HashSet::new();
    }
    // Propagate packed-binary candidacy through trivial dominating self-Phis (`Phi(d, [(pre, init), (latch, d)])`).
    let nb = func.blocks.len();
    let mut preds: Vec<Vec<usize>> = vec![Vec::new(); nb];
    for (bi, blk) in func.blocks.iter().enumerate() {
        match &blk.exit {
            Some(Exit::Jump(t)) if t.0 < nb => preds[t.0].push(bi),
            Some(Exit::Branch { yes, no, .. }) => {
                if yes.0 < nb {
                    preds[yes.0].push(bi);
                }
                if no.0 < nb && no.0 != yes.0 {
                    preds[no.0].push(bi);
                }
            }
            _ => {}
        }
        if let Some(ft) = blk.fault_target {
            if ft.0 < nb && !preds[ft.0].contains(&bi) {
                preds[ft.0].push(bi);
            }
        }
    }
    let strictly_dominates = |dom_b: usize, target_b: usize| -> bool {
        if dom_b == target_b || rpo_pos[dom_b] >= rpo_pos[target_b] {
            return false;
        }
        if dom_b == 0 {
            return rpo_pos[target_b] != usize::MAX;
        }
        // BFS backwards from target_b to entry 0 without passing through dom_b.
        let mut seen = vec![false; nb];
        let mut stack = vec![target_b];
        seen[target_b] = true;
        while let Some(cur) = stack.pop() {
            if cur == 0 {
                return false;
            }
            for &pr in &preds[cur] {
                if pr != dom_b && !seen[pr] && rpo_pos[pr] != usize::MAX {
                    seen[pr] = true;
                    stack.push(pr);
                }
            }
        }
        true
    };
    let mut self_phi_links: Vec<(Reg, Reg)> = Vec::new();
    let mut allowed_self_phis: std::collections::HashSet<Reg> = std::collections::HashSet::new();
    let mut changed = true;
    while changed {
        changed = false;
        for (bi, block) in func.blocks.iter().enumerate() {
            if rpo_pos[bi] == usize::MAX {
                continue;
            }
            for op in &block.operations {
                let Op::Phi { dest, sources } = op else { continue };
                if candidates.contains(dest)
                    || func.kinds[dest.0] != ValueShape::Binary
                    || def_counts[dest.0] != 1
                    || copies.values().any(|s| s.contains(dest))
                {
                    continue;
                }
                let mut init_opt: Option<Reg> = None;
                let mut ok = !sources.is_empty();
                for &(_, s) in sources {
                    if s == *dest {
                        continue;
                    }
                    match init_opt {
                        None => init_opt = Some(s),
                        Some(p) if p == s => {}
                        Some(_) => {
                            ok = false;
                            break;
                        }
                    }
                }
                if let Some(init) = init_opt.filter(|_| ok) {
                    if candidates.contains(&init)
                        && def_counts[init.0] == 1
                        && def_block[init.0] < nb
                        && strictly_dominates(def_block[init.0], bi)
                    {
                        candidates.insert(*dest);
                        allowed_self_phis.insert(*dest);
                        self_phi_links.push((*dest, init));
                        changed = true;
                    }
                }
            }
        }
    }
    for block in &func.blocks {
        for op in &block.operations {
            match op {
                Op::Call { name, .. }
                    if callees.contains_key(name)
                        && functions.get(name.as_str()).is_some_and(|c| {
                            inline_binary_loop_leaf(c, functions) || inline_match_leaf_packed_safe(c)
                        }) => {}
                Op::Phi { dest, .. } if allowed_self_phis.contains(dest) => {}
                _ => {
                    for r in celc_mir::nested::operand_iter(op) {
                        candidates.remove(&r);
                    }
                }
            }
        }
        match &block.exit {
            Some(Exit::Return(r)) | Some(Exit::Branch { condition: r, .. }) => {
                candidates.remove(r);
            }
            Some(Exit::ReturnCaptured { reply, values }) => {
                for r in reply.iter().chain(values) {
                    candidates.remove(r);
                }
            }
            _ => {}
        }
    }
    // Bidirectional closure: a packed self-Phi and its dominating producer must stay packed or heap together.
    let mut link_changed = true;
    while link_changed {
        link_changed = false;
        for &(phi_d, init_r) in &self_phi_links {
            let has_d = candidates.contains(&phi_d);
            let has_i = candidates.contains(&init_r);
            if has_d != has_i {
                candidates.remove(&phi_d);
                candidates.remove(&init_r);
                link_changed = true;
            }
        }
    }
    candidates
}

fn find_ephemeral_pack_u64(func: &Function) -> std::collections::HashMap<usize, (Reg, Reg)> {
    use super::host_call::DirectTableOp;
    let mut cand: Vec<Option<(usize, Reg, Reg)>> = vec![None; func.kinds.len()];
    for (bi, block) in func.blocks.iter().enumerate() {
        for op in &block.operations {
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
                    cand[dest.0] = Some((bi, args[0], args[1]));
                }
            }
        }
    }
    for (bi, block) in func.blocks.iter().enumerate() {
        for op in &block.operations {
            match op {
                Op::Call { name, args, .. } | Op::CallUnit { name, args }
                    if super::host_call::direct_table_op(name).is_some() =>
                {
                    let dop = super::host_call::direct_table_op(name).unwrap();
                    let bin_indices: &[usize] = match dop {
                        DirectTableOp::PdictGet | DirectTableOp::PdictErase | DirectTableOp::PtermGet | DirectTableOp::PtermErase => &[0],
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
                    };
                    for (idx, r) in args.iter().enumerate() {
                        if bin_indices.contains(&idx) {
                            if cand[r.0].is_some_and(|(def_bi, _, _)| def_bi != bi) {
                                cand[r.0] = None;
                            }
                        } else {
                            cand[r.0] = None;
                        }
                    }
                }
                _ => {
                    for r in celc_mir::nested::operand_iter(op) {
                        cand[r.0] = None;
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
    let mut out = std::collections::HashMap::new();
    for (idx, entry) in cand.into_iter().enumerate() {
        if let Some((_, w, l)) = entry {
            out.insert(idx, (w, l));
        }
    }
    out
}

#[inline]
fn emit_pdict_hash_u64_swapped(
    builder: &mut FunctionBuilder,
    k_ne: ClifVal,
    k_swapped: Option<ClifVal>,
) -> ClifVal {
    super::shared_fast_ops::emit_pdict_hash_u64_swapped(builder, k_ne, k_swapped)
}
#[allow(dead_code)]
fn _old_emit_pdict_hash_u64_swapped(
    builder: &mut FunctionBuilder,
    k_ne: ClifVal,
    k_swapped: Option<ClifVal>,
) -> ClifVal {
    let r1 = builder.ins().rotl_imm(k_ne, 1);
    let kb = k_swapped.unwrap_or_else(|| builder.ins().bswap(k_ne));
    let folded = builder.ins().bxor(r1, kb);
    let x = builder.ins().imul_imm(folded, crate::process_dict::PDICT_H1 as i64);
    let s32 = builder.ins().ushr_imm(x, 32);
    builder.ins().bxor(x, s32)
}

fn try_emit_ephemeral_u64_pair(
    builder: &mut FunctionBuilder,
    reg: Reg,
    regs: &[Vec<ClifVal>],
    const_ints: &[Option<u64>],
    ephemeral_pack_u64: &std::collections::HashMap<usize, (Reg, Reg)>,
) -> Option<(ClifVal, ClifVal)> {
    let &(word_reg, little_reg) = ephemeral_pack_u64.get(&reg.0)?;
    let word = regs[word_reg.0][0];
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
            let l = regs[little_reg.0][0];
            if cfg!(target_endian = "little") {
                (builder.ins().select(l, word, sw), builder.ins().select(l, sw, word))
            } else {
                (builder.ins().select(l, sw, word), builder.ins().select(l, word, sw))
            }
        }
    };
    Some(pair)
}

fn try_emit_ephemeral_u64_ne(
    builder: &mut FunctionBuilder,
    reg: Reg,
    regs: &[Vec<ClifVal>],
    const_ints: &[Option<u64>],
    ephemeral_pack_u64: &std::collections::HashMap<usize, (Reg, Reg)>,
) -> Option<ClifVal> {
    try_emit_ephemeral_u64_pair(builder, reg, regs, const_ints, ephemeral_pack_u64).map(|(k, _)| k)
}

fn emit_binary_slice_args(
    builder: &mut FunctionBuilder,
    reg: Reg,
    slot: Option<cranelift_codegen::ir::StackSlot>,
    blob_slot_idx: u8,
    regs: &[Vec<ClifVal>],
    const_ints: &[Option<u64>],
    ephemeral_pack_u64: &std::collections::HashMap<usize, (Reg, Reg)>,
    ephemeral_blobs: &std::collections::HashMap<usize, (Reg, Reg, u64, usize)>,
    helpers: &mut RuntimeHelperRefs<'_>,
    ctx_ptr: ClifVal,
    ptr_ty: cranelift_codegen::ir::Type,
) -> (ClifVal, ClifVal) {
    if let Some(&(word_reg, little_reg, const_id, total_len)) = ephemeral_blobs.get(&reg.0) {
        let sidx = builder.ins().iconst(types::I8, i64::from(blob_slot_idx));
        let word = regs[word_reg.0][0];
        let l_raw = regs[little_reg.0][0];
        let little = if builder.func.dfg.value_type(l_raw) == types::I8 {
            l_raw
        } else {
            builder.ins().ireduce(types::I8, l_raw)
        };
        let cid = builder.ins().iconst(types::I64, const_id as i64);
        let call = helpers.call_fill_ephemeral_blob(builder, &[ctx_ptr, sidx, word, little, cid]);
        let ptr = builder.inst_results(call)[0];
        let len = builder.ins().iconst(ptr_ty, total_len as i64);
        return (ptr, len);
    }
    if let (Some(&(word_reg, little_reg)), Some(ss)) = (ephemeral_pack_u64.get(&reg.0), slot) {
        let word = regs[word_reg.0][0];
        let bytes_word = match const_ints[little_reg.0] {
            Some(0) => {
                if cfg!(target_endian = "little") {
                    builder.ins().bswap(word)
                } else {
                    word
                }
            }
            Some(_) => {
                if cfg!(target_endian = "little") {
                    word
                } else {
                    builder.ins().bswap(word)
                }
            }
            None => {
                let sw = builder.ins().bswap(word);
                let l = regs[little_reg.0][0];
                if cfg!(target_endian = "little") {
                    builder.ins().select(l, word, sw)
                } else {
                    builder.ins().select(l, sw, word)
                }
            }
        };
        builder.ins().stack_store(bytes_word, ss, 0);
        let ptr = builder.ins().stack_addr(ptr_ty, ss, 0);
        let len = builder.ins().iconst(ptr_ty, 8);
        return (ptr, len);
    }
    let h = regs[reg.0][0];
    let hdrs = builder.ins().load(ptr_ty, MemFlags::trusted(), ctx_ptr, OFF_BINARY_HEADERS_PTR);
    let off = builder.ins().ishl_imm(h, 4);
    let addr = builder.ins().iadd(hdrs, off);
    let ptr = builder.ins().load(ptr_ty, MemFlags::trusted(), addr, 0);
    let len = builder.ins().load(ptr_ty, MemFlags::trusted(), addr, 8);
    (ptr, len)
}

fn collect_cross_block_uses(func: &Function) -> std::collections::HashSet<Reg> {
    let mut def_block: Vec<Option<usize>> = vec![None; func.kinds.len()];
    for (b_idx, block) in func.blocks.iter().enumerate() {
        for op in &block.operations {
            for r in celc_mir::nested::defined_register_iter(op) {
                def_block[r.0] = Some(b_idx);
            }
        }
    }
    let mut cross = std::collections::HashSet::new();
    for (b_idx, block) in func.blocks.iter().enumerate() {
        for op in &block.operations {
            for r in celc_mir::nested::operand_iter(op) {
                if def_block[r.0].is_some_and(|d| d != b_idx) {
                    cross.insert(r);
                }
            }
        }
        match &block.exit {
            Some(Exit::Return(r)) | Some(Exit::Branch { condition: r, .. }) => {
                if def_block[r.0].is_some_and(|d| d != b_idx) {
                    cross.insert(*r);
                }
            }
            Some(Exit::ReturnCaptured { reply, values }) => {
                for r in reply.iter().chain(values) {
                    if def_block[r.0].is_some_and(|d| d != b_idx) {
                        cross.insert(*r);
                    }
                }
            }
            _ => {}
        }
    }
    cross
}

fn resolve_const_jump(
    func: &Function,
    costs: &[u64],
    block_phis: &[Vec<(Reg, Vec<(celc_mir::nested::Block, Reg)>)>],
    cross_block_uses: &std::collections::HashSet<Reg>,
    from_block: usize,
    start_target: usize,
    known_consts: &[Option<u64>],
    proven_tag: Option<(Reg, u32)>,
) -> Option<usize> {
    let mut cur = start_target;
    let mut env: std::collections::HashMap<Reg, u64> = std::collections::HashMap::new();
    for (dest, sources) in &block_phis[cur] {
        let (_, src) = sources.iter().find(|(b, _)| b.0 == from_block)?;
        let val = known_consts.get(src.0).and_then(|v| *v)?;
        env.insert(*dest, val);
    }
    let mut steps = 0usize;
    loop {
        if steps >= 12 || costs[cur] != 0 {
            break;
        }
        let block = &func.blocks[cur];
        let mut pure = true;
        for op in &block.operations {
            match op {
                Op::Phi { dest, .. } => {
                    if cross_block_uses.contains(dest) {
                        pure = false;
                        break;
                    }
                }
                Op::Const { dest, value } => {
                    if cross_block_uses.contains(dest) {
                        pure = false;
                        break;
                    }
                    let v = match value {
                        celc_mir::sum_layout::Value::U64(n) => Some(*n),
                        celc_mir::sum_layout::Value::I64(n) => Some(*n as u64),
                        celc_mir::sum_layout::Value::Bool(b) => Some(u64::from(*b)),
                        _ => None,
                    };
                    if let Some(n) = v {
                        env.insert(*dest, n);
                    } else {
                        pure = false;
                        break;
                    }
                }
                Op::Clone { dest, source } => {
                    if cross_block_uses.contains(dest) {
                        pure = false;
                        break;
                    }
                    let v = env.get(source).copied().or_else(|| known_consts.get(source.0).and_then(|x| *x));
                    if let Some(n) = v {
                        env.insert(*dest, n);
                    } else {
                        pure = false;
                        break;
                    }
                }
                Op::Test { dest, source, variant } => {
                    if cross_block_uses.contains(dest) {
                        pure = false;
                        break;
                    }
                    if let (Some((psrc, ptag)), Some((vtag, _))) = (
                        proven_tag,
                        ShapeLayout::variant_info(&func.kinds[source.0], *variant),
                    ) {
                        if *source == psrc {
                            env.insert(*dest, u64::from(ptag == vtag));
                        } else {
                            pure = false;
                            break;
                        }
                    } else {
                        pure = false;
                        break;
                    }
                }
                Op::Equal { dest, left, right } => {
                    if cross_block_uses.contains(dest) {
                        pure = false;
                        break;
                    }
                    let l = env.get(left).copied().or_else(|| known_consts.get(left.0).and_then(|x| *x));
                    let r = env.get(right).copied().or_else(|| known_consts.get(right.0).and_then(|x| *x));
                    if let (Some(a), Some(b)) = (l, r) {
                        env.insert(*dest, u64::from(a == b));
                    } else {
                        pure = false;
                        break;
                    }
                }
                _ => {
                    pure = false;
                    break;
                }
            }
        }
        if !pure {
            break;
        }
        let next = match &block.exit {
            Some(Exit::Jump(t)) => t.0,
            Some(Exit::Branch { condition, yes, no }) => {
                let c = env.get(condition).copied().or_else(|| known_consts.get(condition.0).and_then(|x| *x));
                match c {
                    Some(v) => if v != 0 { yes.0 } else { no.0 },
                    None => break,
                }
            }
            _ => break,
        };
        let mut next_env = std::collections::HashMap::new();
        let mut phis_ok = true;
        for (dest, sources) in &block_phis[next] {
            if let Some((_, src)) = sources.iter().find(|(b, _)| b.0 == cur) {
                if let Some(val) = env.get(src).copied().or_else(|| known_consts.get(src.0).and_then(|x| *x)) {
                    next_env.insert(*dest, val);
                } else {
                    phis_ok = false;
                    break;
                }
            } else {
                phis_ok = false;
                break;
            }
        }
        if !phis_ok {
            break;
        }
        cur = next;
        env = next_env;
        steps += 1;
    }
    if cur != start_target && block_phis[cur].is_empty() {
        Some(cur)
    } else {
        None
    }
}

#[derive(Default)]
struct JitLowerStats {
    scratch_vec: bool,
    idx_total: u32,
    idx_guarded: u32,
    idx_hoisted: u32,
    with_idx_total: u32,
    with_idx_inlined: u32,
    with_idx_guarded: u32,
    with_idx_fallback: u32,
    sparse_skipped: u32,
    sparse_total: u32,
    push_total: u32,
    push_inlined: u32,
    push_fallback: u32,
    pop_total: u32,
    pop_inlined: u32,
    pop_fallback: u32,
    vec_insert_c: u32,
    vec_remove_c: u32,
    map_ops_c: u32,
    atomic_inlined: u32,
    host_direct: u32,
    host_fused_u64: u32,
    host_ephemeral_pack: u32,
    host_discard_ok: u32,
    host_generic: u32,
    generic_host_names: Vec<String>,
}

fn jit_stats_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var_os("CEL_JIT_STATS")
            .is_some_and(|v| !v.is_empty() && v != "0")
    })
}

impl JitLowerStats {
    fn has_activity(&self) -> bool {
        self.idx_total > 0
            || self.with_idx_total > 0
            || self.push_total > 0
            || self.pop_total > 0
            || self.vec_insert_c > 0
            || self.vec_remove_c > 0
            || self.map_ops_c > 0
            || self.atomic_inlined > 0
            || self.host_direct > 0
            || self.host_generic > 0
    }

    fn emit(&self, func_name: &str, code_bytes: usize) {
        if !self.has_activity() {
            return;
        }
        let mut parts: Vec<String> = Vec::new();
        if self.scratch_vec {
            parts.push("scratch_vec=1".into());
        }
        if self.idx_total > 0 {
            parts.push(format!(
                "idx={}(guard={},hoist={})",
                self.idx_total, self.idx_guarded, self.idx_hoisted
            ));
        }
        if self.with_idx_total > 0 {
            let sparse = if self.sparse_total > 0 {
                format!(",sparse_skip={}/{}", self.sparse_skipped, self.sparse_total)
            } else {
                String::new()
            };
            parts.push(format!(
                "with_idx={}/{}(guard={},fb={}{})",
                self.with_idx_inlined, self.with_idx_total, self.with_idx_guarded, self.with_idx_fallback, sparse
            ));
        }
        if self.push_total > 0 {
            parts.push(format!(
                "push={}/{}(fb={})",
                self.push_inlined, self.push_total, self.push_fallback
            ));
        }
        if self.pop_total > 0 {
            parts.push(format!(
                "pop={}/{}(fb={})",
                self.pop_inlined, self.pop_total, self.pop_fallback
            ));
        }
        if self.atomic_inlined > 0 || self.host_direct > 0 || self.host_generic > 0 {
            let mut hp = Vec::new();
            if self.atomic_inlined > 0 {
                hp.push(format!("atomic_inl={}", self.atomic_inlined));
            }
            if self.host_direct > 0 {
                hp.push(format!(
                    "direct={}(fuse={},pack={},disc={})",
                    self.host_direct, self.host_fused_u64, self.host_ephemeral_pack, self.host_discard_ok
                ));
            }
            if self.host_generic > 0 {
                hp.push(format!(
                    "generic={}[{}]",
                    self.host_generic,
                    self.generic_host_names.join(",")
                ));
            }
            parts.push(format!("host:{{{}}}", hp.join(" ")));
        }
        if self.map_ops_c > 0 || self.vec_insert_c > 0 || self.vec_remove_c > 0 {
            parts.push(format!(
                "c_ops:{{map={},ins={},rem={}}}",
                self.map_ops_c, self.vec_insert_c, self.vec_remove_c
            ));
        }
        eprintln!(
            "[CEL_JIT_STATS] fn={} code={}B | {}",
            func_name,
            code_bytes,
            parts.join(" | ")
        );
    }
}


enum FusedConstBinConcat {
    LeftConst { left: Reg, const_id: u64 },
    PackU64Const { word: Reg, little: Reg, const_id: u64 },
}

fn find_fused_const_binary_concats(
    func: &Function,
    ephemeral_pack_u64: &std::collections::HashMap<usize, (Reg, Reg)>,
    const_bytes: &mut Vec<std::sync::Arc<[u8]>>,
) -> (std::collections::HashMap<usize, FusedConstBinConcat>, std::collections::HashSet<usize>, std::collections::HashMap<usize, (Reg, Reg, u64, usize)>) {
    let mut use_counts = vec![0u32; func.kinds.len()];
    for block in &func.blocks {
        for op in &block.operations {
            for r in celc_mir::nested::operand_iter(op) {
                if r.0 < use_counts.len() {
                    use_counts[r.0] = use_counts[r.0].saturating_add(1);
                }
            }
        }
        match &block.exit {
            Some(Exit::Return(r)) => {
                if r.0 < use_counts.len() { use_counts[r.0] = use_counts[r.0].saturating_add(1); }
            }
            Some(Exit::Branch { condition, .. }) => {
                if condition.0 < use_counts.len() { use_counts[condition.0] = use_counts[condition.0].saturating_add(1); }
            }
            Some(Exit::ReturnCaptured { reply, values }) => {
                for r in reply.iter().chain(values) {
                    if r.0 < use_counts.len() { use_counts[r.0] = use_counts[r.0].saturating_add(1); }
                }
            }
            _ => {}
        }
    }
    let mut fused = std::collections::HashMap::new();
    let mut skipped = std::collections::HashSet::new();
    for block in &func.blocks {
        let mut const_defs: std::collections::HashMap<usize, &celc_mir::sum_layout::SharedBytes> = std::collections::HashMap::new();
        let mut pack_defs: std::collections::HashMap<usize, (Reg, Reg)> = std::collections::HashMap::new();
        for op in &block.operations {
            match op {
                Op::Const { dest, value: celc_mir::sum_layout::Value::Bytes(bytes) }
                    if func.kinds[dest.0] == ValueShape::Binary && use_counts[dest.0] == 1 =>
                {
                    const_defs.insert(dest.0, bytes);
                }
                Op::Call { dest, name, args }
                    if args.len() == 2
                        && !ephemeral_pack_u64.contains_key(&dest.0)
                        && use_counts[dest.0] == 1
                        && matches!(super::codecs::operation(name), Some(super::codecs::Codec::Value(celc_parser::value_builtins::ValueBuiltin::BinaryPackU64))) =>
                {
                    pack_defs.insert(dest.0, (args[0], args[1]));
                }
                Op::BinaryConcat { dest, left, right }
                    if *left != *right && const_defs.contains_key(&right.0) =>
                {
                    let bytes = const_defs.remove(&right.0).unwrap();
                    let const_id = if let Some(pos) = const_bytes.iter().position(|e| e.as_ref() == bytes.as_slice()) {
                        pos as u64
                    } else {
                        let pos = const_bytes.len() as u64;
                        const_bytes.push(std::sync::Arc::<[u8]>::from(bytes.as_slice()));
                        pos
                    };
                    skipped.insert(right.0);
                    if let Some((word, little)) = pack_defs.remove(&left.0) {
                        skipped.insert(left.0);
                        fused.insert(dest.0, FusedConstBinConcat::PackU64Const { word, little, const_id });
                    } else {
                        fused.insert(dest.0, FusedConstBinConcat::LeftConst { left: *left, const_id });
                    }
                }
                _ => {}
            }
        }
    }
    // Identify PackU64Const concats used solely as DirectTableOp binary args in the same block (<= 4096B).
    let mut eph_cand: std::collections::HashMap<usize, (usize, Reg, Reg, u64, usize)> = std::collections::HashMap::new();
    for (bi, block) in func.blocks.iter().enumerate() {
        for op in &block.operations {
            if let Op::BinaryConcat { dest, .. } = op {
                if let Some(FusedConstBinConcat::PackU64Const { word, little, const_id }) = fused.get(&dest.0) {
                    let total_len = 8 + const_bytes[*const_id as usize].len();
                    if total_len <= 4096 && use_counts[dest.0] == 1 {
                        eph_cand.insert(dest.0, (bi, *word, *little, *const_id, total_len));
                    }
                }
            }
        }
    }
    if !eph_cand.is_empty() {
        use super::host_call::DirectTableOp;
        for (bi, block) in func.blocks.iter().enumerate() {
            for op in &block.operations {
                match op {
                    Op::Call { name, args, .. } | Op::CallUnit { name, args }
                        if super::host_call::direct_table_op(name).is_some() =>
                    {
                        let dop = super::host_call::direct_table_op(name).unwrap();
                        let bin_indices: &[usize] = match dop {
                            DirectTableOp::PdictGet | DirectTableOp::PdictErase | DirectTableOp::PtermGet | DirectTableOp::PtermErase => &[0],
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
                            _ => &[],
                        };
                        for (idx, r) in args.iter().enumerate() {
                            if bin_indices.contains(&idx) {
                                if eph_cand.get(&r.0).is_some_and(|&(def_bi, ..)| def_bi != bi) {
                                    eph_cand.remove(&r.0);
                                }
                            } else {
                                eph_cand.remove(&r.0);
                            }
                        }
                    }
                    _ => {
                        for r in celc_mir::nested::operand_iter(op) {
                            eph_cand.remove(&r.0);
                        }
                    }
                }
            }
            match &block.exit {
                Some(Exit::Return(r)) | Some(Exit::Branch { condition: r, .. }) => {
                    eph_cand.remove(&r.0);
                }
                Some(Exit::ReturnCaptured { reply, values }) => {
                    for r in reply.iter().chain(values) {
                        eph_cand.remove(&r.0);
                    }
                }
                _ => {}
            }
        }
    }
    let eph_blobs: std::collections::HashMap<usize, (Reg, Reg, u64, usize)> = eph_cand
        .into_iter()
        .map(|(k, (_, w, l, cid, tlen))| (k, (w, l, cid, tlen)))
        .collect();
    for &k in eph_blobs.keys() {
        fused.remove(&k);
    }
    (fused, skipped, eph_blobs)
}


fn find_scratch_pack_u64_for_fast_table(
    func: &Function,
    ephemeral_pack_u64: &std::collections::HashMap<usize, (Reg, Reg)>,
    fused_skips: &std::collections::HashSet<usize>,
) -> std::collections::HashMap<usize, u8> {
    let mut use_counts = vec![0u32; func.kinds.len()];
    for block in &func.blocks {
        for op in &block.operations {
            for r in celc_mir::nested::operand_iter(op) {
                if r.0 < use_counts.len() {
                    use_counts[r.0] = use_counts[r.0].saturating_add(1);
                }
            }
        }
        match &block.exit {
            Some(Exit::Return(r)) | Some(Exit::Branch { condition: r, .. }) => {
                if r.0 < use_counts.len() { use_counts[r.0] = use_counts[r.0].saturating_add(1); }
            }
            Some(Exit::ReturnCaptured { reply, values }) => {
                for r in reply.iter().chain(values) {
                    if r.0 < use_counts.len() { use_counts[r.0] = use_counts[r.0].saturating_add(1); }
                }
            }
            _ => {}
        }
    }
    let mut result = std::collections::HashMap::new();
    for block in &func.blocks {
        // Track pending single-use pack_u64 defs in this block that have not been crossed by an intervening non-pack Call.
        let mut pending: std::collections::HashSet<usize> = std::collections::HashSet::new();
        for op in &block.operations {
            match op {
                Op::Call { dest, name, args }
                    if args.len() == 2
                        && !ephemeral_pack_u64.contains_key(&dest.0)
                        && !fused_skips.contains(&dest.0)
                        && use_counts[dest.0] == 1
                        && matches!(name.as_str(), "std::binary::pack_u64" | "std::binary::pack_i64") =>
                {
                    pending.insert(dest.0);
                }
                Op::Call { name, args, .. } | Op::CallUnit { name, args } => {
                    if let Some(bin_indices) = super::host_call::fast_table_borrowed_bin_args(name) {
                        for (slot, &arg_idx) in bin_indices.iter().enumerate() {
                            if let Some(&r) = args.get(arg_idx) {
                                if pending.remove(&r.0) {
                                    result.insert(r.0, (slot & 1) as u8);
                                }
                            }
                        }
                    }
                    // Any call clears remaining pending defs to guarantee scratch slot isolation.
                    pending.clear();
                }
                _ => {}
            }
        }
    }
    result
}

fn find_elided_binary_slice_lens(
    func: &Function,
) -> (std::collections::HashSet<usize>, std::collections::HashMap<usize, (Reg, Reg, Reg)>) {
    let mut use_counts = vec![0u32; func.kinds.len()];
    for block in &func.blocks {
        for op in &block.operations {
            for r in celc_mir::nested::operand_iter(op) {
                if r.0 < use_counts.len() {
                    use_counts[r.0] = use_counts[r.0].saturating_add(1);
                }
            }
        }
        match &block.exit {
            Some(Exit::Return(r)) | Some(Exit::Branch { condition: r, .. }) => {
                if r.0 < use_counts.len() { use_counts[r.0] = use_counts[r.0].saturating_add(1); }
            }
            Some(Exit::ReturnCaptured { reply, values }) => {
                for r in reply.iter().chain(values) {
                    if r.0 < use_counts.len() { use_counts[r.0] = use_counts[r.0].saturating_add(1); }
                }
            }
            _ => {}
        }
    }
    let mut skipped_slices = std::collections::HashSet::new();
    let mut len_map = std::collections::HashMap::new();
    for block in &func.blocks {
        let mut slice_defs: std::collections::HashMap<usize, (Reg, Reg, Reg)> = std::collections::HashMap::new();
        for op in &block.operations {
            match op {
                Op::Slice { dest, source, start, end }
                    if func.kinds[source.0] == ValueShape::Binary
                        && func.kinds[start.0] == ValueShape::U64
                        && func.kinds[end.0] == ValueShape::U64
                        && use_counts[dest.0] == 1 =>
                {
                    slice_defs.insert(dest.0, (*source, *start, *end));
                }
                Op::Len { dest, source } => {
                    if let Some(triple) = slice_defs.remove(&source.0) {
                        skipped_slices.insert(source.0);
                        len_map.insert(dest.0, triple);
                    }
                }
                _ => {}
            }
        }
    }
    (skipped_slices, len_map)
}

#[allow(clippy::vec_box)]
pub(super) fn compile_function(
    module: &mut JITModule,
    ctx: &mut Context,
    func: &Function,
    func_id: FuncId,
    trampoline_id: Option<FuncId>,
    internal_ids: &HashMap<String, FuncId>,
    functions: &HashMap<&str, &Function>,
    bridged_callees: &std::collections::HashSet<&str>,
    reaches_bridge: &std::collections::HashSet<&str>,
    helper_ids: &mut RuntimeHelperIds,
    fn_ctx: &mut FunctionBuilderContext,
    const_texts: &mut Vec<String>,
    const_bytes: &mut Vec<std::sync::Arc<[u8]>>,
    dispatch_tables: &mut Vec<Box<super::branches::DispatchTable>>,
    clone_shapes: &mut Vec<ValueShape>,
    mut host_heap_ops: Option<&mut super::host_heap::Operations>,
    host_escaping_carriers: Option<&std::collections::HashSet<String>>,
    host_calls: &mut super::host_call::Calls,
    guarded_safe_ops: Option<&std::collections::HashSet<Reg>>,
) -> Result<usize, String> {
    module.clear_context(ctx);
    ctx.func.signature = internal_signature(module, func)?;

    let recursive_frames = scalar_self_recursion(func);
    let schedule = crate::jit_fuel::Schedule::new(func, crate::jit_fuel::ordinary(func));
    let subtrees = if recursive_frames && module.target_config().pointer_type() == types::I64 {
        super::scalar_subtrees::Table::compile(module, &mut ctx.func, func, &schedule.costs)?
    } else { None };
    // Scalar recursion spends most of its time crossing guest call boundaries.
    // Keep ownership of the ABI register throughout this tree.
    let fuel = if recursive_frames && fuel_register::ENABLED { Counter::Pinned } else { Counter::Local };
    let trampoline = trampoline_id.map(|tid| module.declare_func_in_func(tid, &mut ctx.func));
    let grow = trampoline.map(|_| helper_ids.grow_stack_in_func(module, &mut ctx.func, fuel));
    let vector_plan = VectorPlan::build(func, None);
    let views = super::sequence_views::index_views(func, functions);
    let guarded_indices = celc_mir::vector_liveness::guarded_indices(func);
    let view_lengths: std::collections::HashSet<_> = views.values().copied().collect();
    let mut view_data = HashMap::new();
    let resets = celc_mir::vector_liveness::private_vec_resets(func).unwrap_or_default();
    let mut callee_refs: HashMap<String, FuncRef> = HashMap::new();
    let mut scalar_trees = std::collections::HashSet::new();
    for block in &func.blocks {
        for op in &block.operations {
            if let Op::Call { name, .. } | Op::CallUnit { name, .. } = op {
                if celc_mir::nested::exc_intrinsic_signature(name).is_some()
                    || print_builtin_kind(name).is_some() || classify_heap_intrinsic(name).is_some()
                    || super::codecs::operation(name).is_some() || super::host_call::recognizes(name)
                    || bridged_callees.contains(name.as_str()) {
                    continue;
                }
                if !callee_refs.contains_key(name) {
                    let cid = *internal_ids.get(name).ok_or_else(|| format!("missing callee {name}"))?;
                    callee_refs.insert(name.clone(), module.declare_func_in_func(cid, &mut ctx.func));
                    if name != &func.name && functions.get(name.as_str()).is_some_and(|f| scalar_self_recursion(f)) {
                        scalar_trees.insert(name.as_str());
                    }
                }
            }
        }
    }

    let result_slots: Vec<types::Type> = match &func.signature.result {
        Some(res) => ShapeLayout::of(res).ok_or("unsupported result shape")?.slots,
        None => Vec::new(),
    };

    let mod_ptr_ty = module.target_config().pointer_type();
    let mut helpers = RuntimeHelperRefs::new(module, helper_ids, &mut ctx.func, fuel);
    let mut builder = FunctionBuilder::new(&mut ctx.func, fn_ctx);

    let has_fault_targets = func.blocks.iter().any(|b| b.fault_target.is_some());

    // 1. Entry prologue: check and update call depth.
    let prologue = builder.create_block();
    builder.append_block_params_for_function_params(prologue);
    let prologue_fault_block = builder.create_block();
    builder.set_cold_block(prologue_fault_block);
    builder.append_block_param(prologue_fault_block, types::I8);
    let fault_block = builder.create_block();
    builder.set_cold_block(fault_block);
    builder.append_block_param(fault_block, types::I8);
    let fault_epilogue_block = builder.create_block();
    builder.set_cold_block(fault_epilogue_block);
    builder.append_block_param(fault_epilogue_block, types::I8);

    let scratch_vec_info = if has_fault_targets { None } else { find_local_scratch_vec(func, vector_plan.as_ref()) };
    let extra_vec_infos = if has_fault_targets { Vec::new() } else { find_extra_cached_vecs(func, vector_plan.as_ref(), scratch_vec_info.as_ref().map(|sv| &sv.4)) };
    let mut jit_stats = jit_stats_enabled().then(|| JitLowerStats { scratch_vec: scratch_vec_info.is_some(), ..Default::default() });

    // Compute live registers (fixed-point backwards through Phis) to prune dead Phis
    // that would otherwise consume registers and cause spills in tight loops.
    let mut live_regs = vec![false; func.kinds.len()];
    for &src in resets.values() {
        live_regs[src.0] = true;
    }
    for block in &func.blocks {
        for op in &block.operations {
            if !matches!(op, Op::Phi { .. }) {
                let mut handled_cached_vec = false;
                for aliases in scratch_vec_info.iter().map(|sv| &sv.4).chain(extra_vec_infos.iter().map(|sv| &sv.4)) {
                    match op {
                        Op::VecPush { source, value, .. } if aliases.contains(source) => {
                            live_regs[value.0] = true;
                            handled_cached_vec = true;
                            break;
                        }
                        Op::Len { source, .. } if aliases.contains(source) => {
                            handled_cached_vec = true;
                            break;
                        }
                        Op::Index { source, index, .. } if aliases.contains(source) => {
                            live_regs[index.0] = true;
                            handled_cached_vec = true;
                            break;
                        }
                        Op::WithIndex { source, index, value, .. } if aliases.contains(source) => {
                            live_regs[index.0] = true;
                            live_regs[value.0] = true;
                            handled_cached_vec = true;
                            break;
                        }
                        _ => {}
                    }
                }
                if handled_cached_vec {
                    continue;
                }
                for r in celc_mir::nested::operand_iter(op) {
                    live_regs[r.0] = true;
                }
            }
        }
        match &block.exit {
            Some(Exit::Return(r)) | Some(Exit::Branch { condition: r, .. }) => {
                live_regs[r.0] = true;
            }
            Some(Exit::ReturnCaptured { reply, values }) => {
                for r in reply.iter().chain(values) {
                    live_regs[r.0] = true;
                }
            }
            _ => {}
        }
    }
    let mut phi_changed = true;
    while phi_changed {
        phi_changed = false;
        for block in &func.blocks {
            for op in &block.operations {
                if let Op::Phi { dest, sources } = op {
                    if live_regs[dest.0] {
                        for &(_, src) in sources {
                            if !live_regs[src.0] {
                                live_regs[src.0] = true;
                                phi_changed = true;
                            }
                        }
                    }
                }
            }
        }
    }

    // Collect live Phi metadata and detect large integer BSTs BEFORE creating Cranelift blocks,
    // so skipped BST interior blocks are never allocated in Cranelift's CFG.
    type BlockPhis = Vec<(Reg, Vec<(MirBlock, Reg)>)>;
    let mut block_phis: Vec<BlockPhis> = Vec::with_capacity(func.blocks.len());
    for block in &func.blocks {
        let mut phis = Vec::new();
        for op in &block.operations {
            if let Op::Phi { dest, sources } = op {
                if live_regs[dest.0] {
                    phis.push((*dest, sources.clone()));
                }
            }
        }
        block_phis.push(phis);
    }
    let mut predecessors = vec![0; func.blocks.len()];
    for body in &func.blocks {
        if let Some(ft) = body.fault_target {
            predecessors[ft.0] += 1;
        }
        match body.exit {
            Some(Exit::Jump(b)) => predecessors[b.0] += 1,
            Some(Exit::Branch { yes, no, .. }) => { predecessors[yes.0] += 1; predecessors[no.0] += 1; }
            _ => {}
        }
    }
    let copies = vector_plan.as_ref().map(|plan| super::phi::copy_edges(func, plan, &resets)).unwrap_or_default();
    let (dispatch_plans, dispatch_skipped) = if has_fault_targets {
        (HashMap::new(), vec![false; func.blocks.len()])
    } else {
        super::branches::detect_int_dispatch_tables(
            func, &predecessors, &block_phis, &copies, &schedule.costs,
        )
    };
    let mut dispatch_param_slots: HashMap<usize, cranelift_codegen::ir::StackSlot> = HashMap::new();
    let mut param_fold_const_slots: HashMap<(usize, usize), (cranelift_codegen::ir::StackSlot, usize)> = HashMap::new();
    for (&root_idx, plan) in &dispatch_plans {
        if let Some(pf) = &plan.param_fold {
            let ss = builder.create_sized_stack_slot(cranelift_codegen::ir::StackSlotData::new(
                cranelift_codegen::ir::StackSlotKind::ExplicitSlot,
                (super::branches::MAX_PARAM_SLOTS * 8) as u32,
                3,
            ));
            dispatch_param_slots.insert(root_idx, ss);
            for &(op_idx, slot_idx) in &pf.const_op_slots {
                param_fold_const_slots.insert((pf.template_block.0, op_idx), (ss, slot_idx));
            }
        }
    }
    let mut mir_blocks: Vec<Block> = Vec::with_capacity(func.blocks.len());
    for (b_idx, phis) in block_phis.iter().enumerate() {
        if dispatch_skipped[b_idx] {
            mir_blocks.push(prologue);
            continue;
        }
        let cb = builder.create_block();
        for (dest, _) in phis {
            let layout = ShapeLayout::of(&func.kinds[dest.0]).ok_or("unsupported phi shape")?;
            for ty in layout.slots {
                builder.append_block_param(cb, ty);
            }
        }
        mir_blocks.push(cb);
    }

    let dead_ok_results = find_dead_ok_results(func, &live_regs);
    let (fused_get_map, fused_unpack_map, fused_unpack_clones) = find_fused_get_unpack_u64(func);
    let fused_walk = find_fused_ordered_walk_u64(func);
    let (fused_get_len_sites, fused_get_len_bins) = find_fused_get_len(func);
    let mut fused_get_actual_len: std::collections::HashMap<usize, ClifVal> = std::collections::HashMap::new();
    let mut fused_get_unpacked_val: std::collections::HashMap<usize, ClifVal> = std::collections::HashMap::new();
    let (skip_div_rems, div_cmps) = find_divisibility_rems(func);
    let ephemeral_pack_u64 = find_ephemeral_pack_u64(func);
    let (fused_const_bin_concats, fused_const_bin_skips, ephemeral_blobs) = find_fused_const_binary_concats(func, &ephemeral_pack_u64, const_bytes);
    let scratch_pack_u64 = find_scratch_pack_u64_for_fast_table(func, &ephemeral_pack_u64, &fused_const_bin_skips);
    let (elided_bin_slices, elided_bin_slice_lens) = find_elided_binary_slice_lens(func);
    const INLINE_BUDGET_LIMIT: usize = 640;
    let ephemeral_packed_regs = find_ephemeral_packed_binaries(func, functions, &callee_refs, &copies, &schedule.order, INLINE_BUDGET_LIMIT);
    let mut ephemeral_packed_bins: HashMap<Reg, (ClifVal, usize)> = HashMap::new();
    let mut next_inline_var: u32 = 64;
    let (ephemeral_bin_slot0, ephemeral_bin_slot1) = if !ephemeral_pack_u64.is_empty() {
        let s0 = builder.create_sized_stack_slot(cranelift_codegen::ir::StackSlotData::new(
            cranelift_codegen::ir::StackSlotKind::ExplicitSlot,
            8,
            3,
        ));
        let s1 = builder.create_sized_stack_slot(cranelift_codegen::ir::StackSlotData::new(
            cranelift_codegen::ir::StackSlotKind::ExplicitSlot,
            8,
            3,
        ));
        (Some(s0), Some(s1))
    } else {
        (None, None)
    };

    // Bind function parameters into `regs`.
    let mut regs: Vec<Vec<ClifVal>> = vec![Vec::new(); func.kinds.len()];
    builder.switch_to_block(prologue);
    let params: Vec<ClifVal> = builder.block_params(prologue).to_vec();
    let ctx_ptr = params[0];
    fuel.begin_frame(&mut builder, ctx_ptr);
    let depth_rem = params[1];
    let return_abi = ReturnAbi::of(func);
    let guards_depth = !callee_refs.is_empty();
    if guards_depth {
        guard_stack(&mut builder, &params, trampoline.expect("trampoline for non-leaf"), grow.expect("grow_stack"), return_abi, prologue_fault_block);
    }
    let direct = direct_arguments(func)?;
    let mut cursor = 0;
    for (&reg, shape) in func.parameters.iter().zip(&func.signature.parameters) {
        let layout = ShapeLayout::of(shape).ok_or("unsupported param shape")?;
        let width = layout.slots.len();
        regs[reg.0] = if direct {
            params[2 + cursor..2 + cursor + width].to_vec()
        } else {
            layout.slots.into_iter().enumerate().map(|(i, ty)| {
                let raw = load_slot(&mut builder, ctx_ptr, OFF_ARG_SLOTS, (cursor + i) as i32 * 8);
                unpack_slot_from_i64(&mut builder, raw, ty)
            }).collect()
        };
        cursor += width;
    }

    let keep_frame_live = !recursive_frames && !inline_scalar_leaf(func)
        && !celc_mir::nested::small_aggregate_leaf(func);
    let next_rem = if recursive_frames {
        enter_scalar_recursion(&mut builder, ctx_ptr, depth_rem, func, prologue_fault_block, guards_depth)
    } else {
        let next = enter_frame(&mut builder, ctx_ptr, depth_rem, prologue_fault_block, guards_depth);
        reserve_frame(&mut builder, ctx_ptr, prologue_fault_block, func, keep_frame_live);
        next
    };
    let elided_clones = find_elided_clones(func, functions);
    let binary_slice_plan = analyze_binary_slices(func, &elided_clones);
    let mut walk_len_vars: Vec<Variable> = Vec::with_capacity(fused_walk.group_count);
    for _ in 0..fused_walk.group_count {
        let v = Variable::from_u32(next_inline_var);
        next_inline_var += 1;
        builder.declare_var(v, types::I64);
        let z = builder.ins().iconst(types::I64, 0);
        builder.def_var(v, z);
        walk_len_vars.push(v);
    }
    let cached_inline_frame = can_cache_inline_frames(
        func, &schedule, functions, &callee_refs, &elided_clones, &binary_slice_plan, &ephemeral_packed_regs,
    ).then(|| {
        let frame = Variable::from_u32(1);
        builder.declare_var(frame, types::I64);
        let empty = builder.ins().iconst(types::I64, 0);
        builder.def_var(frame, empty);
        frame
    });
    let local_scratch_vec = scratch_vec_info.map(|(b0, op0, slots, max_len, aliases)| {
        let ptr_ty = mod_ptr_ty;
        let sv_handle_slot = builder.create_sized_stack_slot(StackSlotData::new(
            StackSlotKind::ExplicitSlot,
            8,
            3,
        ));
        let v_ptr = Variable::from_u32(3);
        let v_len = Variable::from_u32(4);
        let v_cap = Variable::from_u32(5);
        builder.declare_var(v_ptr, ptr_ty);
        builder.declare_var(v_len, types::I64);
        builder.declare_var(v_cap, types::I64);
        let none = builder.ins().iconst(types::I64, -1);
        let zero = builder.ins().iconst(types::I64, 0);
        let zero_ptr = builder.ins().iconst(ptr_ty, 0);
        builder.ins().stack_store(none, sv_handle_slot, 0);
        builder.def_var(v_ptr, zero_ptr);
        builder.def_var(v_len, zero);
        builder.def_var(v_cap, zero);
        (b0, op0, slots, max_len, sv_handle_slot, v_ptr, v_len, v_cap, aliases)
    });
    let extra_cached_vecs: Vec<_> = extra_vec_infos
        .into_iter()
        .enumerate()
        .map(|(idx, (b0, op0, slots, max_len, aliases))| {
            let ptr_ty = mod_ptr_ty;
            let sv_handle_slot = builder.create_sized_stack_slot(StackSlotData::new(
                StackSlotKind::ExplicitSlot,
                8,
                3,
            ));
            let base_var = 10u32 + (idx as u32) * 3;
            let v_ptr = Variable::from_u32(base_var);
            let v_len = Variable::from_u32(base_var + 1);
            let v_cap = Variable::from_u32(base_var + 2);
            builder.declare_var(v_ptr, ptr_ty);
            builder.declare_var(v_len, types::I64);
            builder.declare_var(v_cap, types::I64);
            let none = builder.ins().iconst(types::I64, -1);
            let zero = builder.ins().iconst(types::I64, 0);
            let zero_ptr = builder.ins().iconst(ptr_ty, 0);
            builder.ins().stack_store(none, sv_handle_slot, 0);
            builder.def_var(v_ptr, zero_ptr);
            builder.def_var(v_len, zero);
            builder.def_var(v_cap, zero);
            (b0, op0, slots, max_len, sv_handle_slot, v_ptr, v_len, v_cap, aliases)
        })
        .collect();
    let shape_uses_host_heap = |s: &ValueShape, has_ops: bool| -> bool {
        has_ops && host_escaping_carriers.is_none_or(|set| super::shape_mentions_any_carrier(s, set))
    };
    let func_uses_host_carrier = host_heap_ops.is_some()
        && host_escaping_carriers
            .is_none_or(|set| func.kinds.iter().any(|k| super::shape_mentions_any_carrier(k, set)));
    let readonly_list = is_readonly_list_scan(func);
    let hoisted_heap_view = (!func_uses_host_carrier && readonly_list).then(|| {
        let pure_len = builder.ins().load(types::I64, MemFlags::trusted(), ctx_ptr, OFF_HEAP_PURE_PREFIX);
        let data_ptr = builder.ins().load(types::I64, MemFlags::trusted(), ctx_ptr, OFF_HEAP_INLINE_PTR);
        let cons_bytes_len = builder.ins().load(types::I64, MemFlags::trusted(), ctx_ptr, OFF_CONS_BYTES_LEN);
        let cons_ptr = builder.ins().load(types::I64, MemFlags::trusted(), ctx_ptr, OFF_CONS_CELLS_PTR);
        let cons_bit = builder.ins().iconst(types::I64, CONS_HANDLE_BIT as i64);
        let cons_ptr_biased = builder.ins().iadd(cons_ptr, cons_bit);
        (pure_len, data_ptr, cons_bytes_len, cons_ptr_biased, cons_bit)
    });
    let hoisted_host_heap_view = (func_uses_host_carrier && readonly_list).then(|| {
        let cur_len = builder.ins().load(types::I64, MemFlags::trusted(), ctx_ptr, OFF_HOST_CELLS_LEN);
        let cells_ptr = builder.ins().load(types::I64, MemFlags::trusted(), ctx_ptr, OFF_HOST_CELLS_PTR);
        (cur_len, cells_ptr)
    });
    let heap_rewind_var = (!has_fault_targets && can_rewind_heap_cells(func, functions)).then(|| {
        let v = Variable::from_u32(6);
        let v_cons = Variable::from_u32(7);
        builder.declare_var(v, types::I64);
        builder.declare_var(v_cons, types::I64);
        let saved = builder.ins().load(types::I64, MemFlags::trusted(), ctx_ptr, OFF_HEAP_CELLS_LEN);
        let saved_cons = builder.ins().load(types::I64, MemFlags::trusted(), ctx_ptr, OFF_CONS_BYTES_LEN);
        builder.def_var(v, saved);
        builder.def_var(v_cons, saved_cons);
        (v, v_cons)
    });
    let binary_rewind_var = (!has_fault_targets && can_rewind_binaries(func, functions, bridged_callees, &binary_slice_plan)).then(|| {
        let v_bin = Variable::from_u32(next_inline_var);
        next_inline_var += 1;
        let v_vm = Variable::from_u32(next_inline_var);
        next_inline_var += 1;
        let v_heap = Variable::from_u32(next_inline_var);
        next_inline_var += 1;
        builder.declare_var(v_bin, types::I64);
        builder.declare_var(v_vm, types::I64);
        builder.declare_var(v_heap, types::I64);
        let call_bin = helpers.call_binary_mark(&mut builder, &[ctx_ptr]);
        let saved_bin = builder.inst_results(call_bin)[0];
        builder.def_var(v_bin, saved_bin);
        let call_vm = helpers.call_vec_map_mark(&mut builder, &[ctx_ptr]);
        let saved_vm = builder.inst_results(call_vm)[0];
        builder.def_var(v_vm, saved_vm);
        let saved_heap = builder.ins().load(types::I64, MemFlags::trusted(), ctx_ptr, OFF_LIVE_BYTES);
        builder.def_var(v_heap, saved_heap);
        (v_bin, v_vm, v_heap)
    });
    let text_rewind_var = (!has_fault_targets && can_rewind_texts(func, functions, bridged_callees)).then(|| {
        let v_text = Variable::from_u32(next_inline_var);
        next_inline_var += 1;
        builder.declare_var(v_text, types::I64);
        let call_text = helpers.call_text_mark(&mut builder, &[ctx_ptr]);
        let saved_text = builder.inst_results(call_text)[0];
        builder.def_var(v_text, saved_text);
        v_text
    });
    let has_binary_param = func.parameters.iter().any(|r| func.kinds[r.0] == ValueShape::Binary);
    let readonly_binaries = has_binary_param && func.blocks.iter().enumerate().all(|(bi, b)| {
        b.operations.iter().enumerate().all(|(oi, op)| match op {
            Op::BinaryNew { .. }
            | Op::BinaryPush { .. }
            | Op::BinaryConcat { .. }
            | Op::CallUnit { .. } => false,
            Op::Slice { source, .. } if func.kinds[source.0] == ValueShape::Binary => {
                binary_slice_plan.ephemeral.contains(&(bi, oi))
            }
            Op::Clone { dest, source } if func.kinds[source.0] == ValueShape::Binary => {
                elided_clones.contains(dest)
            }
            Op::WithIndex { source, .. } if func.kinds[source.0] == ValueShape::Binary => false,
            Op::Call { name, .. } => {
                functions.get(name.as_str()).is_some_and(|callee| inline_scalar_leaf(callee))
            }
            _ => true,
        })
    });
    let no_binary_alloc_after_block0 = func.blocks.len() > 1
        && predecessors[0] == 0
        && func.blocks.iter().enumerate().skip(1).all(|(bi, b)| {
            b.operations.iter().enumerate().all(|(oi, op)| match op {
                Op::BinaryNew { .. }
                | Op::BinaryPush { .. }
                | Op::BinaryConcat { .. }
                | Op::CallUnit { .. } => false,
                Op::Slice { source, .. } if func.kinds[source.0] == ValueShape::Binary => {
                    binary_slice_plan.ephemeral.contains(&(bi, oi))
                }
                Op::Clone { dest, source } if func.kinds[source.0] == ValueShape::Binary => {
                    elided_clones.contains(dest)
                }
                Op::WithIndex { source, .. } if func.kinds[source.0] == ValueShape::Binary => false,
                Op::Call { dest, name, .. } => {
                    functions
                        .get(name.as_str())
                        .is_some_and(|callee| {
                            inline_leaf_cost(callee, functions).is_some()
                                && (leaf_is_alloc_free(callee, functions)
                                    || ephemeral_packed_regs.contains(dest))
                        })
                }
                _ => true,
            })
        });
    let mut entry_bin_hdrs: HashMap<Reg, (ClifVal, ClifVal)> = HashMap::new();
    if readonly_binaries {
        let pty = builder.func.dfg.value_type(ctx_ptr);
        for &param_reg in &func.parameters {
            if func.kinds[param_reg.0] == ValueShape::Binary {
                let hdr = super::ops::sequence_header(&mut builder, ctx_ptr, regs[param_reg.0][0], super::OFF_BINARY_HEADERS_PTR);
                let p = builder.ins().load(pty, MemFlags::trusted(), hdr, 0);
                let l = builder.ins().load(types::I64, MemFlags::trusted(), hdr, 8);
                entry_bin_hdrs.insert(param_reg, (p, l));
            }
        }
    }
    let is_heap_seq = |s: &ValueShape| match s {
        ValueShape::Vector(_) | ValueShape::Slice(_) => true,
        ValueShape::Array(e, n) => !super::is_inline_array(e, *n),
        _ => false,
    };
    let has_vec_param = func.parameters.iter().any(|r| is_heap_seq(&func.kinds[r.0]));
    let readonly_vecs = has_vec_param
        && func.blocks.iter().all(|b| {
            b.operations.iter().all(|op| match op {
                Op::VecNew { .. }
                | Op::VecFrom { .. }
                | Op::VecPush { .. }
                | Op::VecPop { .. }
                | Op::VecClear { .. }
                | Op::VecReverse { .. }
                | Op::VecExtend { .. }
                | Op::VecReserve { .. }
                | Op::VecTruncate { .. }
                | Op::VecSwap { .. }
                | Op::VecInsert { .. }
                | Op::VecRemove { .. }
                | Op::Slice { .. }
                | Op::CallUnit { .. } => false,
                Op::WithIndex { dest, .. } | Op::Array { dest, .. } => {
                    matches!(&func.kinds[dest.0], ValueShape::Array(e, n) if super::is_inline_array(e, *n))
                }
                Op::Const { dest, .. } => !is_heap_seq(&func.kinds[dest.0]),
                Op::Clone { dest, .. } | Op::VecClone { dest, .. } => {
                    func.kinds[dest.0].is_copy_value() || elided_clones.contains(dest)
                }
                Op::Index { dest, .. } => {
                    func.kinds[dest.0].is_copy_value() || elided_clones.contains(dest)
                }
                Op::Call { name, .. } => functions.get(name.as_str()).is_some_and(|callee| {
                    inline_leaf_cost(callee, functions).is_some()
                        && leaf_is_alloc_free(callee, functions)
                }),
                _ => true,
            })
        });
    let mut entry_vec_hdrs: HashMap<Reg, (ClifVal, ClifVal)> = HashMap::new();
    if readonly_vecs {
        let pty = builder.func.dfg.value_type(ctx_ptr);
        for &param_reg in &func.parameters {
            if let ValueShape::Slice(elem) = &func.kinds[param_reg.0] {
                let (p, l) = super::ops::load_slice_view_guarded(
                    &mut builder,
                    ctx_ptr,
                    elem,
                    regs[param_reg.0][0],
                    regs[param_reg.0][1],
                )?;
                entry_vec_hdrs.insert(param_reg, (p, l));
            } else if is_heap_seq(&func.kinds[param_reg.0]) {
                let hdr = super::ops::sequence_header(&mut builder, ctx_ptr, regs[param_reg.0][0], super::OFF_VEC_HEADERS_PTR);
                let p = builder.ins().load(pty, MemFlags::trusted(), hdr, 0);
                let l = builder.ins().uload32(MemFlags::trusted(), hdr, 8);
                entry_vec_hdrs.insert(param_reg, (p, l));
            }
        }
    }
    builder.ins().jump(mir_blocks[0], &[]);

    // Prologue fault block (frame_bytes not yet reserved into OFF_LIVE_BYTES).
    builder.switch_to_block(prologue_fault_block);
    let p_fault_code = builder.block_params(prologue_fault_block)[0];
    builder.ins().jump(fault_epilogue_block, &[p_fault_code]);

    // Post-prologue fault block (release frame_bytes before returning fault code to caller).
    builder.switch_to_block(fault_block);
    let b_fault_code = builder.block_params(fault_block)[0];
    if keep_frame_live {
        release_frame(&mut builder, ctx_ptr, func);
    }
    builder.ins().jump(fault_epilogue_block, &[b_fault_code]);

    // Shared fault epilogue (depth is passed by register, so no restore store needed).
    builder.switch_to_block(fault_epilogue_block);
    let fault_code = builder.block_params(fault_epilogue_block)[0];
    fuel.write_abi(&mut builder, ctx_ptr);
    let fault_u32 = builder.ins().uextend(types::I32, fault_code);
    builder.ins().store(MemFlags::trusted(), fault_u32, ctx_ptr, OFF_FAULT);
    if return_abi != ReturnAbi::Scratch {
        let control = if return_abi == ReturnAbi::ByteAndWord {
            let status = builder.ins().uextend(types::I16, fault_code);
            builder.ins().ishl_imm(status, 8)
        } else { fault_code };
        let z = builder.ins().iconst(types::I64, 0);
        builder.ins().return_(&[control, z]);
    } else {
        builder.ins().return_(&[fault_code]);
    }

    // 2. Compute RPO and identify loop headers (targets of back-edges).
    let crate::jit_fuel::Schedule { order: rpo, headers: needs_safepoint, costs } = schedule;

    // Track known 64-bit integer constants for fast division/remainder/shift lowering.
    let mut const_ints: Vec<Option<u64>> = vec![None; func.kinds.len()];
    let mut const_tags: Vec<Option<u64>> = vec![None; func.kinds.len()];
    let cross_block_uses = collect_cross_block_uses(func);
    let mut ephemeral_bin_slices: HashMap<Reg, (ClifVal, ClifVal)> = HashMap::new();
    let ephemeral_concat_map_keys: HashMap<Reg, (Reg, Reg)> = {
        let mut reg_total_uses = vec![0u32; func.kinds.len()];
        for b in &func.blocks {
            for op in &b.operations {
                for r in celc_mir::nested::operand_iter(op) {
                    reg_total_uses[r.0] = reg_total_uses[r.0].saturating_add(1);
                }
            }
            match &b.exit {
                Some(Exit::Return(r)) | Some(Exit::Branch { condition: r, .. }) => {
                    reg_total_uses[r.0] = reg_total_uses[r.0].saturating_add(1);
                }
                Some(Exit::ReturnCaptured { reply, values }) => {
                    for r in reply.iter().chain(values) {
                        reg_total_uses[r.0] = reg_total_uses[r.0].saturating_add(1);
                    }
                }
                _ => {}
            }
        }
        let mut fused = HashMap::new();
        for b in &func.blocks {
            for (oi, op) in b.operations.iter().enumerate() {
                if let Op::TextConcat { dest, left, right } = op {
                    if func.kinds[dest.0] == ValueShape::HeapText
                        && !cross_block_uses.contains(dest)
                        && reg_total_uses[dest.0] == 1
                    {
                        let mut safe = true;
                        let mut matched_get = false;
                        for next_op in &b.operations[oi + 1..] {
                            if let Op::MapGet { source: m, key: k, .. } = next_op {
                                if k == dest {
                                    matched_get = func.kinds[m.0]
                                        .map_parts()
                                        .is_ok_and(|(ks, _)| *ks == ValueShape::HeapText);
                                    break;
                                }
                            }
                            if celc_mir::nested::operand_iter(next_op).any(|r| r == *dest) {
                                break;
                            }
                            if matches!(
                                next_op,
                                Op::TextConcat { .. }
                                    | Op::TextSplice { .. }
                                    | Op::TextTruncate { .. }
                                    | Op::Call { .. }
                                    | Op::CallUnit { .. }
                            ) {
                                safe = false;
                                break;
                            }
                        }
                        if safe && matched_get {
                            fused.insert(*dest, (*left, *right));
                        }
                    }
                }
            }
        }
        fused
    };

    let mut inline_budget = INLINE_BUDGET;
    let recursive_base = (!has_fault_targets)
        .then(|| celc_mir::nested::unsigned_identity_base(func))
        .flatten()
        .and_then(|(arm, limit)| (!needs_safepoint[arm.0]).then_some(limit));
    let mut safe_midpoint_ops = super::branches::checked_midpoint_ops(func, &predecessors);
    safe_midpoint_ops.extend(super::branches::checked_induction_ops(func, &predecessors));
    let (u64_range_safe, u64_ranges) = super::branches::checked_u64_range_ops(func, functions);
    safe_midpoint_ops.extend(u64_range_safe);
    if let Some(gs) = guarded_safe_ops {
        safe_midpoint_ops.extend(gs.iter().copied());
    }
    let reverse_cons_loop = if !has_fault_targets && !func_uses_host_carrier {
        local_scratch_vec.as_ref().and_then(|sv| {
            find_reverse_cons_loop(func, &block_phis, &predecessors, &costs, &sv.8)
        })
    } else {
        None
    };

    let mut selected = dispatch_skipped;
    let mut threaded_targets = vec![false; func.blocks.len()];
    let mut rpo_pos: Vec<usize> = vec![usize::MAX; func.blocks.len()];
    for (pos, &b) in rpo.iter().enumerate() {
        rpo_pos[b] = pos;
    }
    // Identify loop headers with a Jump back-edge so we can hoist the safepoint
    // call into a dominating outer header (depth 1) and keep the inner loop
    // (depth 2) completely call-free for register allocation.
    #[inline]
    fn flat_u64_struct_arity(shape: &ValueShape) -> Option<usize> {
        if let ValueShape::Struct { fields, .. } = shape {
            if (1..=8).contains(&fields.len()) && fields.iter().all(|(_, fs)| *fs == ValueShape::U64) {
                return Some(fields.len());
            }
        }
        None
    }
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum UnrollIndexKind {
        BinaryByte,
        VecU64,
        VecF64,
        VecFlatU64Struct(u8),
    }
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum UnrollLimit {
        InvariantReg(Reg),
        SeqLen { seq: Reg, is_vec: bool },
    }
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum PreheaderU64 {
        Const(u64),
        Inv(Reg),
        InvMul(Reg, Reg),
    }
    #[derive(Clone, Copy, PartialEq, Eq)]
    struct IvAffine {
        stride: PreheaderU64,
        base: PreheaderU64,
    }
    #[derive(Clone)]
    enum ScalarBodyStep {
        Op(usize, usize), // (block_idx, op_idx)
        IndexRead {
            dest: Reg,
            source: Reg,
            kind: UnrollIndexKind,
            index: Reg,
        },
        InlineScalarCall {
            dest: Reg,
            callee_name: String,
            args: Vec<Reg>,
            leaf_proven_safe: std::collections::HashSet<Reg>,
        },
        Select2 {
            pre_ops: Vec<(usize, usize)>,
            pre_cost: i64,
            cond: Reg,
            cond2: Option<(Reg, bool)>, // Some((c2, true)) => cond & c2; Some((c2, false)) => cond | c2
            yes_ops: Vec<(usize, usize)>,
            no_ops: Vec<(usize, usize)>,
            join_phis: Vec<(Reg, Reg, Reg)>, // (dest, yes_reg, no_reg)
            extra_yes_cost: i64,
            extra_no_cost: i64,
        },
    }
    struct AffineRecurrence {
        phi_reg: Reg,
        dest_reg: Reg,
        a: u64,
        c: u64,
        mask: u64,
    }
    struct TreeReduction {
        phi_idx: usize,
        phi_reg: Reg,
        add_dest: Reg,
        term_reg: Reg,
        proven_safe: bool,
    }
    struct UnrolledScalarLoop {
        iv_phi_idx: usize,
        limit: UnrollLimit,
        iter_cost: u64,
        max_iter_cost: u64,
        steps: Vec<ScalarBodyStep>,
        latch_phi_sources: Vec<Reg>,
        affine_recs: Vec<AffineRecurrence>,
        tree_reductions: Vec<TreeReduction>,
        proven_no_ovf: std::collections::HashSet<Reg>,
        indexed_sources: Vec<(Reg, bool)>,
        indexed_checks: Vec<(Reg, IvAffine)>,
        small_u64_guards: Vec<Reg>,
        inline_leaves: Vec<String>,
    }
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum VecUpdateElemKind {
        U64,
        F64,
        FlatU64Struct(u8),
    }
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum VecUpdateLimit {
        InvariantReg(Reg),
        PhiVecLen,
    }
    struct VectorUpdateLoop {
        iv_phi_idx: usize,
        vec_phi_idx: usize,
        limit: VecUpdateLimit,
        elem_kind: VecUpdateElemKind,
        iter_cost: u64,
        read_elem_reg: Option<Reg>,
        load_slot_mask: u8,
        store_slot_mask: u8,
        write_val_reg: Reg,
        steps: Vec<(usize, usize)>,
        latch_phi_sources: Vec<Reg>,
        proven_no_ovf: std::collections::HashSet<Reg>,
    }
    struct BinaryPushLoop {
        iv_phi_idx: usize,
        bin_phi_idx: usize,
        limit: Reg,
        iter_cost: u64,
        steps: Vec<(usize, usize, Option<Reg>)>, // (block, op_idx, Some(byte_val_reg) if BinaryPush else None)
        push_count: usize,
        latch_phi_sources: Vec<Reg>,
        small_u64_guards: Vec<Reg>,
        bytes_proven_u8: bool,
    }
    fn is_unroll_scalar_op_ext(
        func: &Function,
        op: &Op,
        safe_ops: &std::collections::HashSet<Reg>,
        allow_spec_ovf: bool,
    ) -> bool {
        match op {
            Op::Const { dest, value } => matches!(
                (&func.kinds[dest.0], value),
                (ValueShape::U64, celc_mir::sum_layout::Value::U64(_))
                    | (ValueShape::Bool, celc_mir::sum_layout::Value::Bool(_))
                    | (
                        ValueShape::Float(celc_mir::sum_layout::FloatKind::F64),
                        celc_mir::sum_layout::Value::Float(celc_mir::sum_layout::FloatValue::F64(_))
                    )
            ),
            Op::Clone { dest, source } => {
                matches!(
                    (&func.kinds[dest.0], &func.kinds[source.0]),
                    (ValueShape::U64, ValueShape::U64)
                        | (ValueShape::Bool, ValueShape::Bool)
                        | (
                            ValueShape::Float(celc_mir::sum_layout::FloatKind::F64),
                            ValueShape::Float(celc_mir::sum_layout::FloatKind::F64)
                        )
                ) || (allow_spec_ovf
                    && flat_u64_struct_arity(&func.kinds[source.0]).is_some()
                    && func.kinds[dest.0] == func.kinds[source.0])
            }
            Op::Field { dest, source, index } if allow_spec_ovf => {
                func.kinds[dest.0] == ValueShape::U64
                    && flat_u64_struct_arity(&func.kinds[source.0]).is_some_and(|a| *index < a)
            }
            Op::Record { dest, fields } if allow_spec_ovf => {
                flat_u64_struct_arity(&func.kinds[dest.0]) == Some(fields.len())
                    && fields.iter().all(|f| func.kinds[f.0] == ValueShape::U64)
            }
            Op::WithField { dest, source, index, value } if allow_spec_ovf => {
                func.kinds[value.0] == ValueShape::U64
                    && func.kinds[dest.0] == func.kinds[source.0]
                    && flat_u64_struct_arity(&func.kinds[source.0]).is_some_and(|a| *index < a)
            }
            Op::Unary { dest, op: uop, value } => matches!(
                (&func.kinds[dest.0], &func.kinds[value.0], uop),
                (ValueShape::Bool, ValueShape::Bool, celc_mir::nested::Unary::Not)
                    | (ValueShape::U64, ValueShape::U64, celc_mir::nested::Unary::BitNot)
                    | (
                        ValueShape::Float(celc_mir::sum_layout::FloatKind::F64),
                        ValueShape::Float(celc_mir::sum_layout::FloatKind::F64),
                        celc_mir::nested::Unary::Neg
                    )
            ),
            Op::Equal { dest, left, right } => {
                func.kinds[dest.0] == ValueShape::Bool
                    && matches!(
                        (&func.kinds[left.0], &func.kinds[right.0]),
                        (ValueShape::U64, ValueShape::U64)
                            | (ValueShape::Bool, ValueShape::Bool)
                            | (
                                ValueShape::Float(celc_mir::sum_layout::FloatKind::F64),
                                ValueShape::Float(celc_mir::sum_layout::FloatKind::F64)
                            )
                    )
            }
            Op::Binary { dest, op: bop, left, right } => {
                if func.kinds[left.0] == ValueShape::Float(celc_mir::sum_layout::FloatKind::F64)
                    && func.kinds[right.0] == ValueShape::Float(celc_mir::sum_layout::FloatKind::F64)
                {
                    return match bop {
                        celc_mir::nested::Binary::Add
                        | celc_mir::nested::Binary::Subtract
                        | celc_mir::nested::Binary::Multiply
                        | celc_mir::nested::Binary::Divide => {
                            func.kinds[dest.0]
                                == ValueShape::Float(celc_mir::sum_layout::FloatKind::F64)
                        }
                        celc_mir::nested::Binary::Less
                        | celc_mir::nested::Binary::LessEqual
                        | celc_mir::nested::Binary::Greater
                        | celc_mir::nested::Binary::GreaterEqual
                        | celc_mir::nested::Binary::NotEqual => {
                            func.kinds[dest.0] == ValueShape::Bool
                        }
                        _ => false,
                    };
                }
                if func.kinds[left.0] != ValueShape::U64 || func.kinds[right.0] != ValueShape::U64 {
                    return false;
                }
                match bop {
                    celc_mir::nested::Binary::Less
                    | celc_mir::nested::Binary::LessEqual
                    | celc_mir::nested::Binary::Greater
                    | celc_mir::nested::Binary::GreaterEqual
                    | celc_mir::nested::Binary::NotEqual => func.kinds[dest.0] == ValueShape::Bool,
                    celc_mir::nested::Binary::Bits(
                        celc_parser::bitwise::Bitwise::And
                        | celc_parser::bitwise::Bitwise::Or
                        | celc_parser::bitwise::Bitwise::Xor,
                    ) => func.kinds[dest.0] == ValueShape::U64,
                    celc_mir::nested::Binary::Add
                    | celc_mir::nested::Binary::Subtract
                    | celc_mir::nested::Binary::Multiply => {
                        func.kinds[dest.0] == ValueShape::U64
                            && (allow_spec_ovf || safe_ops.contains(dest))
                    }
                    celc_mir::nested::Binary::Divide
                    | celc_mir::nested::Binary::Remainder
                    | celc_mir::nested::Binary::Bits(
                        celc_parser::bitwise::Bitwise::Left | celc_parser::bitwise::Bitwise::Right,
                    ) => func.kinds[dest.0] == ValueShape::U64 && safe_ops.contains(dest),
                }
            }
            _ => false,
        }
    }
    #[inline]
    fn is_unroll_scalar_op(
        func: &Function,
        op: &Op,
        safe_ops: &std::collections::HashSet<Reg>,
    ) -> bool {
        is_unroll_scalar_op_ext(func, op, safe_ops, false)
    }
    fn analyze_unroll_scalar_loop(
        func: &Function,
        functions: &HashMap<&str, &Function>,
        u64_ranges: &super::branches::U64RangeInfo,
        h: usize,
        max_rpo: usize,
        loop_set: &std::collections::HashSet<usize>,
        rpo_pos: &[usize],
        def_rpo: &[usize],
        all_preds: &[Vec<usize>],
        block_phis: &[Vec<(Reg, Vec<(MirBlock, Reg)>)>],
        costs: &[u64],
        safe_ops: &std::collections::HashSet<Reg>,
        invariants: &[Reg],
    ) -> Option<UnrolledScalarLoop> {
        let h_pos = rpo_pos[h];
        let phis = &block_phis[h];
        if phis.is_empty() || phis.len() > 8 {
            return None;
        }
        let mut self_phi_aliases: HashMap<Reg, Reg> = HashMap::new();
        for (d, srcs) in phis {
            if matches!(
                func.kinds[d.0],
                ValueShape::U64
                    | ValueShape::Bool
                    | ValueShape::Float(celc_mir::sum_layout::FloatKind::F64)
            ) {
                continue;
            }
            if !ShapeLayout::of(&func.kinds[d.0]).is_some_and(|l| l.slots.len() == 1) {
                return None;
            }
            let mut init_reg: Option<Reg> = None;
            for &(_, s) in srcs {
                if s == *d {
                    continue;
                }
                if def_rpo[s.0] >= h_pos {
                    return None;
                }
                match init_reg {
                    None => init_reg = Some(s),
                    Some(prev) if prev == s => {}
                    Some(_) => return None,
                }
            }
            self_phi_aliases.insert(*d, init_reg?);
        }
        let resolve_inv = |r: Reg| -> Reg { self_phi_aliases.get(&r).copied().unwrap_or(r) };
        // Header may have either `[iv < limit]` (where `limit` is an invariant scalar)
        // or `[lim = Op::Len(seq), iv < lim]` (where `seq` is a loop-invariant Vec/Array/Slice/Binary).
        let h_non_phi: Vec<&Op> = func.blocks[h]
            .operations
            .iter()
            .filter(|op| !matches!(op, Op::Phi { .. }))
            .collect();
        let (cond_reg, iv_phi, unroll_limit) = match h_non_phi.as_slice() {
            [Op::Binary {
                dest: cond_reg,
                op: celc_mir::nested::Binary::Less,
                left: iv_phi,
                right: limit,
            }] => {
                if func.kinds[iv_phi.0] != ValueShape::U64 || func.kinds[limit.0] != ValueShape::U64 {
                    return None;
                }
                if def_rpo[limit.0] >= h_pos || !invariants.contains(limit) {
                    return None;
                }
                (*cond_reg, *iv_phi, UnrollLimit::InvariantReg(*limit))
            }
            [Op::Len { dest: len_d, source: seq }, Op::Binary {
                dest: cond_reg,
                op: celc_mir::nested::Binary::Less,
                left: iv_phi,
                right: limit,
            }] if len_d == limit && def_rpo[resolve_inv(*seq).0] < h_pos => {
                let seq_inv = resolve_inv(*seq);
                if func.kinds[iv_phi.0] != ValueShape::U64 || func.kinds[limit.0] != ValueShape::U64 {
                    return None;
                }
                let is_vec = match &func.kinds[seq_inv.0] {
                    ValueShape::Array(e, n) if super::is_inline_array(e, *n) => return None,
                    ValueShape::Vector(_) | ValueShape::Array(_, _) | ValueShape::Slice(_) => true,
                    ValueShape::Binary => false,
                    _ => return None,
                };
                (*cond_reg, *iv_phi, UnrollLimit::SeqLen { seq: seq_inv, is_vec })
            }
            _ => return None,
        };
        let iv_phi_idx = phis.iter().position(|(d, _)| *d == iv_phi)?;
        let Some(Exit::Branch { condition, yes: body_start, no: exit_blk }) = func.blocks[h].exit
        else {
            return None;
        };
        if condition != cond_reg {
            return None;
        }
        if rpo_pos[body_start.0] <= h_pos || rpo_pos[body_start.0] > max_rpo {
            return None;
        }
        if loop_set.contains(&exit_blk.0) {
            return None;
        }
        // Require a single back-edge predator for header h.
        let back_preds: Vec<usize> = all_preds[h]
            .iter()
            .copied()
            .filter(|&p| rpo_pos[p] >= h_pos && rpo_pos[p] <= max_rpo)
            .collect();
        if back_preds.len() != 1 {
            return None;
        }
        let latch = back_preds[0];
        let mut steps = Vec::new();
        let mut total_ops = 0usize;
        let mut iter_cost = costs[h];
        let mut max_extra_cost = 0u64;
        let mut proven_no_ovf: std::collections::HashSet<Reg> = safe_ops.clone();
        let mut cur = body_start.0;
        let mut visited_count = 0usize;
        let mut bool_consts: HashMap<Reg, bool> = HashMap::new();
        let mut bool_eq_true: HashMap<Reg, Reg> = HashMap::new();
        let mut u64_consts_local: HashMap<Reg, u64> = HashMap::new();
        for (bi_pre, b_pre) in func.blocks.iter().enumerate() {
            if rpo_pos[bi_pre] < h_pos {
                for pre_op in &b_pre.operations {
                    if let Op::Const { dest, value: celc_mir::sum_layout::Value::U64(v) } = pre_op {
                        u64_consts_local.insert(*dest, *v);
                    }
                }
            }
        }
        let mut iv_affine: HashMap<Reg, IvAffine> = HashMap::new();
        iv_affine.insert(
            iv_phi,
            IvAffine { stride: PreheaderU64::Const(1), base: PreheaderU64::Const(0) },
        );
        let mut inv_u64: HashMap<Reg, PreheaderU64> = HashMap::new();
        let mut max_u128: HashMap<Reg, u128> = HashMap::new();
        let mut guard_deps: HashMap<Reg, Vec<Reg>> = HashMap::new();
        const SMALL_GUARD: u128 = 1u128 << 24;
        max_u128.insert(iv_phi, SMALL_GUARD);
        for &inv in invariants {
            if func.kinds[inv.0] == ValueShape::U64 {
                max_u128.insert(inv, SMALL_GUARD);
                guard_deps.insert(inv, vec![inv]);
                inv_u64.insert(inv, PreheaderU64::Inv(inv));
            }
        }
        let mut indexed_sources: Vec<(Reg, bool)> = Vec::new();
        if let UnrollLimit::SeqLen { seq, is_vec } = unroll_limit {
            indexed_sources.push((seq, is_vec));
        }
        let mut indexed_checks: Vec<(Reg, IvAffine)> = Vec::new();
        let mut small_u64_guards: Vec<Reg> = Vec::new();
        let mut inline_leaves: Vec<String> = Vec::new();
        let mut need_limit_small_guard = false;
        loop {
            visited_count += 1;
            if visited_count > 12 {
                return None;
            }
            let blk = &func.blocks[cur];
            iter_cost = iter_cost.checked_add(costs[cur])?;
            for (oi, op) in blk.operations.iter().enumerate() {
                if matches!(op, Op::Phi { .. }) {
                    continue;
                }
                if let Op::Index { dest, source: raw_source, index } = op {
                    let src_resolved = resolve_inv(*raw_source);
                    let source = &src_resolved;
                    let kind = match (&func.kinds[source.0], &func.kinds[dest.0]) {
                        (ValueShape::Binary, ValueShape::U64) => UnrollIndexKind::BinaryByte,
                        (ValueShape::Vector(inner), ValueShape::U64)
                            if **inner == ValueShape::U64 =>
                        {
                            UnrollIndexKind::VecU64
                        }
                        (
                            ValueShape::Vector(inner),
                            ValueShape::Float(celc_mir::sum_layout::FloatKind::F64),
                        ) if **inner
                            == ValueShape::Float(celc_mir::sum_layout::FloatKind::F64) =>
                        {
                            UnrollIndexKind::VecF64
                        }
                        (ValueShape::Vector(inner), dest_s)
                            if flat_u64_struct_arity(inner).is_some() && **inner == *dest_s =>
                        {
                            UnrollIndexKind::VecFlatU64Struct(flat_u64_struct_arity(inner).unwrap() as u8)
                        }
                        _ => return None,
                    };
                    if def_rpo[source.0] >= h_pos {
                        return None;
                    }
                    let &af = iv_affine.get(index)?;
                    let is_vec = kind != UnrollIndexKind::BinaryByte;
                    if !indexed_sources.contains(&(*source, is_vec)) {
                        indexed_sources.push((*source, is_vec));
                    }
                    let chk = (*source, af);
                    if !indexed_checks.contains(&chk) {
                        indexed_checks.push(chk);
                    }
                    for term in [af.stride, af.base] {
                        match term {
                            PreheaderU64::Const(_) => {}
                            PreheaderU64::Inv(r) => {
                                need_limit_small_guard = true;
                                if !small_u64_guards.contains(&r) {
                                    small_u64_guards.push(r);
                                }
                            }
                            PreheaderU64::InvMul(r1, r2) => {
                                need_limit_small_guard = true;
                                if !small_u64_guards.contains(&r1) {
                                    small_u64_guards.push(r1);
                                }
                                if !small_u64_guards.contains(&r2) {
                                    small_u64_guards.push(r2);
                                }
                            }
                        }
                    }
                    if kind == UnrollIndexKind::BinaryByte {
                        max_u128.insert(*dest, 255);
                    }
                    steps.push(ScalarBodyStep::IndexRead {
                        dest: *dest,
                        source: *source,
                        kind,
                        index: *index,
                    });
                    total_ops += 1;
                    if total_ops > 32 {
                        return None;
                    }
                    continue;
                }
                if let Op::Call { dest, name, args } = op {
                    if func.kinds[dest.0] == ValueShape::U64 {
                        if let Some(&leaf) = functions.get(name.as_str()) {
                            if leaf.blocks.len() == 1
                                && leaf.parameters.len() == args.len()
                                && leaf.parameters.iter().zip(args.iter()).all(|(p, a)| {
                                    (leaf.kinds[p.0] == ValueShape::U64 && func.kinds[a.0] == ValueShape::U64)
                                        || (flat_u64_struct_arity(&leaf.kinds[p.0]).is_some()
                                            && leaf.kinds[p.0] == func.kinds[a.0])
                                })
                                && matches!(leaf.blocks[0].exit, Some(Exit::Return(ret)) if leaf.kinds[ret.0] == ValueShape::U64)
                            {
                                let mut used_small_guard = false;
                                let mut call_deps: Vec<Reg> = Vec::new();
                                let arg_ranges: Vec<Option<(u64, u64)>> = args
                                    .iter()
                                    .map(|a| {
                                        if let Some(r) = u64_ranges.regs.get(a.0).copied().flatten() {
                                            Some(r)
                                        } else if let Some(&m) = max_u128.get(a) {
                                            if let Ok(hi) = u64::try_from(m) {
                                                used_small_guard = true;
                                                if let Some(deps) = guard_deps.get(a) {
                                                    for &d in deps {
                                                        if !call_deps.contains(&d) {
                                                            call_deps.push(d);
                                                        }
                                                    }
                                                }
                                                Some((0, hi))
                                            } else {
                                                None
                                            }
                                        } else {
                                            None
                                        }
                                    })
                                    .collect();
                                let (leaf_safe, leaf_rng) = super::branches::checked_u64_range_ops_with_args(
                                    leaf,
                                    Some(&arg_ranges),
                                    None,
                                    None,
                                );
                                let mut leaf_consts: HashMap<Reg, u64> = HashMap::new();
                                let mut leaf_ok = true;
                                for lop in &leaf.blocks[0].operations {
                                    if let Op::Const { dest: ld, value: celc_mir::sum_layout::Value::U64(v) } = lop {
                                        leaf_consts.insert(*ld, *v);
                                    }
                                    let lop_div_ok = matches!(
                                        lop,
                                        Op::Binary { dest: ld, op: celc_mir::nested::Binary::Divide | celc_mir::nested::Binary::Remainder, left: ll, right: lr }
                                            if leaf.kinds[ld.0] == ValueShape::U64
                                                && leaf.kinds[ll.0] == ValueShape::U64
                                                && leaf.kinds[lr.0] == ValueShape::U64
                                                && leaf_consts.get(lr).is_some_and(|&k| k > 0)
                                    );
                                    if !is_unroll_scalar_op_ext(leaf, lop, &leaf_safe, true) && !lop_div_ok {
                                        leaf_ok = false;
                                        break;
                                    }
                                }
                                if leaf_ok {
                                    let lsched = crate::jit_fuel::Schedule::new(leaf, crate::jit_fuel::ordinary(leaf));
                                    iter_cost = iter_cost.checked_add(lsched.costs[0])?;
                                    if !inline_leaves.contains(name) {
                                        inline_leaves.push(name.clone());
                                    }
                                    if used_small_guard {
                                        need_limit_small_guard = true;
                                        for &d in &call_deps {
                                            if !small_u64_guards.contains(&d) {
                                                small_u64_guards.push(d);
                                            }
                                        }
                                    }
                                    if let Some(Exit::Return(ret)) = leaf.blocks[0].exit {
                                        if let Some((_, hi)) = leaf_rng.regs.get(ret.0).copied().flatten() {
                                            max_u128.insert(*dest, hi as u128);
                                            if !call_deps.is_empty() {
                                                guard_deps.insert(*dest, call_deps);
                                            }
                                        }
                                    }
                                    steps.push(ScalarBodyStep::InlineScalarCall {
                                        dest: *dest,
                                        callee_name: name.clone(),
                                        args: args.clone(),
                                        leaf_proven_safe: leaf_safe,
                                    });
                                    total_ops += leaf.blocks[0].operations.len().max(1);
                                    if total_ops > 40 {
                                        return None;
                                    }
                                    continue;
                                }
                            }
                        }
                    }
                    return None;
                }
                let mut op_ok = is_unroll_scalar_op_ext(func, op, safe_ops, true);
                if let Op::Binary { dest, op: bop, left, right } = op {
                    if !op_ok
                        && matches!(bop, celc_mir::nested::Binary::Divide | celc_mir::nested::Binary::Remainder)
                        && func.kinds[dest.0] == ValueShape::U64
                        && func.kinds[left.0] == ValueShape::U64
                        && func.kinds[right.0] == ValueShape::U64
                        && u64_consts_local.get(right).is_some_and(|&k| k > 0)
                    {
                        op_ok = true;
                    }
                    if !proven_no_ovf.contains(dest)
                        && func.kinds[dest.0] == ValueShape::U64
                        && func.kinds[left.0] == ValueShape::U64
                        && func.kinds[right.0] == ValueShape::U64
                    {
                        if let (Some(&lm), Some(&rm)) = (max_u128.get(left), max_u128.get(right)) {
                            let bound = match bop {
                                celc_mir::nested::Binary::Add => lm.checked_add(rm),
                                celc_mir::nested::Binary::Multiply => lm.checked_mul(rm),
                                _ => None,
                            };
                            if let Some(b) = bound {
                                if b <= u64::MAX as u128 {
                                    op_ok = true;
                                    proven_no_ovf.insert(*dest);
                                    need_limit_small_guard = true;
                                    let mut merged_deps: Vec<Reg> = Vec::new();
                                    for &r in &[left, right] {
                                        if let Some(deps) = guard_deps.get(r) {
                                            for &d in deps {
                                                if !small_u64_guards.contains(&d) {
                                                    small_u64_guards.push(d);
                                                }
                                                if !merged_deps.contains(&d) {
                                                    merged_deps.push(d);
                                                }
                                            }
                                        }
                                    }
                                    if !merged_deps.is_empty() {
                                        guard_deps.insert(*dest, merged_deps);
                                    }
                                    max_u128.insert(*dest, b);
                                }
                            }
                        }
                    }
                }
                if !op_ok {
                    return None;
                }
                match op {
                    Op::Const { dest, value: celc_mir::sum_layout::Value::U64(v) } => {
                        u64_consts_local.insert(*dest, *v);
                        max_u128.insert(*dest, *v as u128);
                    }
                    Op::Const { dest, value: celc_mir::sum_layout::Value::Bool(bv) } => {
                        bool_consts.insert(*dest, *bv);
                    }
                    Op::Clone { dest, source } => {
                        if let Some(&c) = u64_consts_local.get(source) {
                            u64_consts_local.insert(*dest, c);
                        }
                        if let Some(&af) = iv_affine.get(source) {
                            iv_affine.insert(*dest, af);
                        }
                        if let Some(&iu) = inv_u64.get(source) {
                            inv_u64.insert(*dest, iu);
                        }
                        if let Some(&m) = max_u128.get(source) {
                            max_u128.insert(*dest, m);
                        }
                        if let Some(deps) = guard_deps.get(source).cloned() {
                            guard_deps.insert(*dest, deps);
                        }
                    }
                    Op::Binary { dest, op: bop, left, right } => {
                        match bop {
                            celc_mir::nested::Binary::Multiply => {
                                if let (Some(&af), Some(&k)) = (iv_affine.get(left), u64_consts_local.get(right)) {
                                    if let (PreheaderU64::Const(a), PreheaderU64::Const(b)) = (af.stride, af.base) {
                                        if k >= 1 && a.saturating_mul(k) <= 8 && b.saturating_mul(k) <= 8 {
                                            iv_affine.insert(*dest, IvAffine { stride: PreheaderU64::Const(a * k), base: PreheaderU64::Const(b * k) });
                                        }
                                    }
                                } else if let (Some(&k), Some(&af)) = (u64_consts_local.get(left), iv_affine.get(right)) {
                                    if let (PreheaderU64::Const(a), PreheaderU64::Const(b)) = (af.stride, af.base) {
                                        if k >= 1 && a.saturating_mul(k) <= 8 && b.saturating_mul(k) <= 8 {
                                            iv_affine.insert(*dest, IvAffine { stride: PreheaderU64::Const(a * k), base: PreheaderU64::Const(b * k) });
                                        }
                                    }
                                } else if let (Some(&af), Some(&PreheaderU64::Inv(inv_r))) = (iv_affine.get(left), inv_u64.get(right)) {
                                    if af.stride == PreheaderU64::Const(1) && af.base == PreheaderU64::Const(0) {
                                        iv_affine.insert(*dest, IvAffine { stride: PreheaderU64::Inv(inv_r), base: PreheaderU64::Const(0) });
                                    }
                                } else if let (Some(&PreheaderU64::Inv(inv_r)), Some(&af)) = (inv_u64.get(left), iv_affine.get(right)) {
                                    if af.stride == PreheaderU64::Const(1) && af.base == PreheaderU64::Const(0) {
                                        iv_affine.insert(*dest, IvAffine { stride: PreheaderU64::Inv(inv_r), base: PreheaderU64::Const(0) });
                                    }
                                } else if let (Some(&PreheaderU64::Inv(r1)), Some(&PreheaderU64::Inv(r2))) = (inv_u64.get(left), inv_u64.get(right)) {
                                    inv_u64.insert(*dest, PreheaderU64::InvMul(r1, r2));
                                }
                                if let (Some(&lm), Some(&rm)) = (max_u128.get(left), max_u128.get(right)) {
                                    if let Some(m) = lm.checked_mul(rm) {
                                        if m <= u64::MAX as u128 {
                                            max_u128.insert(*dest, m);
                                            let mut deps = guard_deps.get(left).cloned().unwrap_or_default();
                                            if let Some(rdeps) = guard_deps.get(right) {
                                                for &d in rdeps { if !deps.contains(&d) { deps.push(d); } }
                                            }
                                            if !deps.is_empty() { guard_deps.insert(*dest, deps); }
                                        }
                                    }
                                }
                            }
                            celc_mir::nested::Binary::Add => {
                                if let (Some(&af), Some(&k)) = (iv_affine.get(left), u64_consts_local.get(right)) {
                                    if let PreheaderU64::Const(b) = af.base {
                                        if b.saturating_add(k) <= 8 {
                                            iv_affine.insert(*dest, IvAffine { stride: af.stride, base: PreheaderU64::Const(b + k) });
                                        }
                                    }
                                } else if let (Some(&k), Some(&af)) = (u64_consts_local.get(left), iv_affine.get(right)) {
                                    if let PreheaderU64::Const(b) = af.base {
                                        if b.saturating_add(k) <= 8 {
                                            iv_affine.insert(*dest, IvAffine { stride: af.stride, base: PreheaderU64::Const(b + k) });
                                        }
                                    }
                                } else if let (Some(&af), Some(&base_inv)) = (iv_affine.get(left), inv_u64.get(right)) {
                                    if af.base == PreheaderU64::Const(0) {
                                        iv_affine.insert(*dest, IvAffine { stride: af.stride, base: base_inv });
                                    }
                                } else if let (Some(&base_inv), Some(&af)) = (inv_u64.get(left), iv_affine.get(right)) {
                                    if af.base == PreheaderU64::Const(0) {
                                        iv_affine.insert(*dest, IvAffine { stride: af.stride, base: base_inv });
                                    }
                                }
                                if let (Some(&lm), Some(&rm)) = (max_u128.get(left), max_u128.get(right)) {
                                    if let Some(m) = lm.checked_add(rm) {
                                        if m <= u64::MAX as u128 {
                                            max_u128.insert(*dest, m);
                                            let mut deps = guard_deps.get(left).cloned().unwrap_or_default();
                                            if let Some(rdeps) = guard_deps.get(right) {
                                                for &d in rdeps { if !deps.contains(&d) { deps.push(d); } }
                                            }
                                            if !deps.is_empty() { guard_deps.insert(*dest, deps); }
                                        }
                                    }
                                }
                            }
                            celc_mir::nested::Binary::Remainder => {
                                if let Some(&k) = u64_consts_local.get(right) {
                                    if k > 0 { max_u128.insert(*dest, (k - 1) as u128); }
                                }
                            }
                            celc_mir::nested::Binary::Bits(celc_parser::bitwise::Bitwise::And) => {
                                if let Some(&k) = u64_consts_local.get(right) {
                                    max_u128.insert(*dest, k as u128);
                                } else if let Some(&k) = u64_consts_local.get(left) {
                                    max_u128.insert(*dest, k as u128);
                                }
                            }
                            _ => {}
                        }
                    }
                    Op::Equal { dest, left, right } if func.kinds[left.0] == ValueShape::Bool => {
                        if bool_consts.get(right) == Some(&true) {
                            bool_eq_true.insert(*dest, *left);
                        } else if bool_consts.get(left) == Some(&true) {
                            bool_eq_true.insert(*dest, *right);
                        }
                    }
                    _ => {}
                }
                steps.push(ScalarBodyStep::Op(cur, oi));
                total_ops += 1;
                if total_ops > 32 {
                    return None;
                }
            }
            if cur == latch {
                if blk.exit != Some(Exit::Jump(MirBlock(h))) {
                    return None;
                }
                break;
            }
            match blk.exit {
                Some(Exit::Jump(next)) => {
                    if rpo_pos[next.0] <= rpo_pos[cur]
                        || rpo_pos[next.0] > max_rpo
                        || all_preds[next.0].len() != 1
                    {
                        return None;
                    }
                    cur = next.0;
                }
                Some(Exit::Branch { condition: bcond, yes, no }) => {
                    if func.kinds[bcond.0] != ValueShape::Bool {
                        return None;
                    }
                    let y = yes.0;
                    let n = no.0;
                    let is_spec_safe = |op: &Op| {
                        is_unroll_scalar_op_ext(func, op, safe_ops, true)
                            && !matches!(
                                op,
                                Op::Binary {
                                    op: celc_mir::nested::Binary::Divide
                                        | celc_mir::nested::Binary::Remainder,
                                    ..
                                }
                            )
                    };
                    // Helper: follow an optional single-pred empty zero-cost Jump block
                    let resolve_branch_blk = |b: usize| -> usize {
                        if let Some(Exit::Jump(nxt)) = func.blocks[b].exit {
                            let nb = nxt.0;
                            if all_preds[nb].len() == 1
                                && costs[nb] == 0
                                && func.blocks[nb].operations.is_empty()
                            {
                                return nb;
                            }
                        }
                        b
                    };
                    let y_br = resolve_branch_blk(y);
                    let n_br = resolve_branch_blk(n);
                    // Check 2-level short-circuit diamonds produced by simplify_cfg:
                    //   SC-AND: cur --(c1)--> (y, n), y [-> y_br] --(c2)--> (t_arm, n), t_arm -> join, n -> join
                    //   SC-OR:  cur --(c1)--> (y, n), n [-> n_br] --(c2)--> (y, f_arm), y -> join, f_arm -> join
                    let (pre_ops, pre_cost_u64, cond2, join, yes_arm_blk, no_arm_blk, yes_ops, no_ops, yes_cost, no_cost) =
                        if all_preds[y].len() == 1
                            && all_preds[n].len() == 2
                            && all_preds[n].contains(&cur)
                            && all_preds[n].contains(&y_br)
                            && matches!(
                                func.blocks[y_br].exit,
                                Some(Exit::Branch { condition: c2, no: f_arm, .. })
                                    if f_arm.0 == n && func.kinds[c2.0] == ValueShape::Bool
                            )
                        {
                            let Some(Exit::Branch { condition: c2, yes: t_arm, .. }) =
                                func.blocks[y_br].exit
                            else {
                                unreachable!()
                            };
                            let ta = t_arm.0;
                            if all_preds[ta].len() != 1 {
                                return None;
                            }
                            let Some(Exit::Jump(ta_join)) = func.blocks[ta].exit else {
                                return None;
                            };
                            let join = ta_join.0;
                            if func.blocks[n].exit != Some(Exit::Jump(MirBlock(join))) {
                                return None;
                            }
                            let mut pops = Vec::new();
                            for (oi, op) in func.blocks[y].operations.iter().enumerate() {
                                if !is_spec_safe(op) {
                                    return None;
                                }
                                pops.push((y, oi));
                            }
                            let mut yops = Vec::new();
                            for (oi, op) in func.blocks[ta].operations.iter().enumerate() {
                                if !is_spec_safe(op) {
                                    return None;
                                }
                                yops.push((ta, oi));
                            }
                            let mut nops = Vec::new();
                            for (oi, op) in func.blocks[n].operations.iter().enumerate() {
                                if !is_spec_safe(op) {
                                    return None;
                                }
                                nops.push((n, oi));
                            }
                            (pops, costs[y], Some((c2, true)), join, ta, n, yops, nops, costs[ta], costs[n])
                        } else if all_preds[n].len() == 1
                            && all_preds[y].len() == 2
                            && all_preds[y].contains(&cur)
                            && all_preds[y].contains(&n_br)
                            && matches!(
                                func.blocks[n_br].exit,
                                Some(Exit::Branch { condition: c2, yes: t_arm, .. })
                                    if t_arm.0 == y && func.kinds[c2.0] == ValueShape::Bool
                            )
                        {
                            let Some(Exit::Branch { condition: c2, no: f_arm, .. }) =
                                func.blocks[n_br].exit
                            else {
                                unreachable!()
                            };
                            let fa = f_arm.0;
                            if all_preds[fa].len() != 1 {
                                return None;
                            }
                            let Some(Exit::Jump(y_join)) = func.blocks[y].exit else {
                                return None;
                            };
                            let join = y_join.0;
                            if func.blocks[fa].exit != Some(Exit::Jump(MirBlock(join))) {
                                return None;
                            }
                            let mut pops = Vec::new();
                            for (oi, op) in func.blocks[n].operations.iter().enumerate() {
                                if !is_spec_safe(op) {
                                    return None;
                                }
                                pops.push((n, oi));
                            }
                            let mut yops = Vec::new();
                            for (oi, op) in func.blocks[y].operations.iter().enumerate() {
                                if !is_spec_safe(op) {
                                    return None;
                                }
                                yops.push((y, oi));
                            }
                            let mut nops = Vec::new();
                            for (oi, op) in func.blocks[fa].operations.iter().enumerate() {
                                if !is_spec_safe(op) {
                                    return None;
                                }
                                nops.push((fa, oi));
                            }
                            (pops, costs[n], Some((c2, false)), join, y, fa, yops, nops, costs[y], costs[fa])
                        } else if all_preds[y].len() == 1
                            && func.blocks[y].exit == Some(Exit::Jump(MirBlock(n)))
                        {
                            // One-sided `if cond -> yes_blk end` where `no` is `join` directly!
                            let mut yops = Vec::new();
                            for (oi, op) in func.blocks[y].operations.iter().enumerate() {
                                if !is_spec_safe(op) {
                                    return None;
                                }
                                yops.push((y, oi));
                            }
                            (Vec::new(), 0u64, None, n, y, cur, yops, Vec::new(), costs[y], 0u64)
                        } else if all_preds[n].len() == 1
                            && func.blocks[n].exit == Some(Exit::Jump(MirBlock(y)))
                        {
                            // Symmetric one-sided `if cond` where `yes` is `join` directly!
                            let mut nops = Vec::new();
                            for (oi, op) in func.blocks[n].operations.iter().enumerate() {
                                if !is_spec_safe(op) {
                                    return None;
                                }
                                nops.push((n, oi));
                            }
                            (Vec::new(), 0u64, None, y, cur, n, Vec::new(), nops, 0u64, costs[n])
                        } else {
                            if all_preds[y].len() != 1 || all_preds[n].len() != 1 {
                                return None;
                            }
                            let Some(Exit::Jump(y_join)) = func.blocks[y].exit else {
                                return None;
                            };
                            let join = y_join.0;
                            let mut yops = Vec::new();
                            for (oi, op) in func.blocks[y].operations.iter().enumerate() {
                                if !is_spec_safe(op) {
                                    return None;
                                }
                                yops.push((y, oi));
                            }
                            let (no_arm_blk, nops, no_arm_cost) =
                                if func.blocks[n].exit == Some(Exit::Jump(MirBlock(join))) {
                                    let mut nops = Vec::new();
                                    for (oi, op) in func.blocks[n].operations.iter().enumerate() {
                                        if !is_spec_safe(op) {
                                            return None;
                                        }
                                        nops.push((n, oi));
                                    }
                                    (n, nops, costs[n])
                                } else if let Some(Exit::Branch {
                                    condition: eq_c,
                                    yes: f_arm,
                                    no: trap_b,
                                }) = func.blocks[n].exit
                                {
                                    if func.blocks[trap_b.0].exit != Some(Exit::Trap)
                                        || !func.blocks[trap_b.0].operations.is_empty()
                                        || all_preds[f_arm.0].len() != 1
                                        || func.blocks[f_arm.0].exit
                                            != Some(Exit::Jump(MirBlock(join)))
                                    {
                                        return None;
                                    }
                                    let n_ops_slice = &func.blocks[n].operations;
                                    if n_ops_slice.len() != 2 {
                                        return None;
                                    }
                                    let Op::Const {
                                        dest: f_const,
                                        value: celc_mir::sum_layout::Value::Bool(false),
                                    } = n_ops_slice[0]
                                    else {
                                        return None;
                                    };
                                    let Op::Equal { dest: eq_d, left, right } = n_ops_slice[1]
                                    else {
                                        return None;
                                    };
                                    let subj = bool_eq_true.get(&bcond).copied().unwrap_or(bcond);
                                    if eq_d != eq_c
                                        || !(((left == bcond || left == subj) && right == f_const)
                                            || ((right == bcond || right == subj)
                                                && left == f_const))
                                    {
                                        return None;
                                    }
                                    let mut nops = Vec::new();
                                    for (oi, op) in func.blocks[f_arm.0].operations.iter().enumerate()
                                    {
                                        if !is_spec_safe(op) {
                                            return None;
                                        }
                                        nops.push((f_arm.0, oi));
                                    }
                                    (f_arm.0, nops, costs[n].checked_add(costs[f_arm.0])?)
                                } else {
                                    return None;
                                };
                            (Vec::new(), 0u64, None, join, y, no_arm_blk, yops, nops, costs[y], no_arm_cost)
                        };
                    if rpo_pos[join] <= rpo_pos[cur] || rpo_pos[join] > max_rpo {
                        return None;
                    }
                    if all_preds[join].len() != 2
                        || !all_preds[join].contains(&yes_arm_blk)
                        || !all_preds[join].contains(&no_arm_blk)
                    {
                        return None;
                    }
                    total_ops += pre_ops.len() + yes_ops.len() + no_ops.len();
                    if total_ops > 36 {
                        return None;
                    }
                    let base_arm_cost = yes_cost.min(no_cost);
                    let extra_yes_cost = (yes_cost - base_arm_cost) as i64;
                    let extra_no_cost = (no_cost - base_arm_cost) as i64;
                    let pre_cost = i64::try_from(pre_cost_u64).ok()?;
                    iter_cost = iter_cost.checked_add(base_arm_cost)?;
                    max_extra_cost = max_extra_cost
                        .checked_add(yes_cost.max(no_cost) - base_arm_cost)?
                        .checked_add(pre_cost_u64)?;
                    let mut join_phis = Vec::new();
                    for (pd, srcs) in &block_phis[join] {
                        if !matches!(
                            func.kinds[pd.0],
                            ValueShape::U64
                                | ValueShape::Bool
                                | ValueShape::Float(celc_mir::sum_layout::FloatKind::F64)
                        ) {
                            return None;
                        }
                        let yr = srcs.iter().find(|(b, _)| b.0 == yes_arm_blk)?.1;
                        let nr = srcs.iter().find(|(b, _)| b.0 == no_arm_blk)?.1;
                        join_phis.push((*pd, yr, nr));
                    }
                    steps.push(ScalarBodyStep::Select2 {
                        pre_ops,
                        pre_cost,
                        cond: bcond,
                        cond2,
                        yes_ops,
                        no_ops,
                        join_phis,
                        extra_yes_cost,
                        extra_no_cost,
                    });
                    cur = join;
                }
                _ => return None,
            }
        }
        if iter_cost == 0 {
            return None;
        }
        // Extract latch sources for each header Phi and verify iv advances by +1.
        let mut latch_phi_sources = Vec::with_capacity(phis.len());
        for (_, srcs) in phis {
            let sr = srcs.iter().find(|(b, _)| b.0 == latch)?.1;
            latch_phi_sources.push(sr);
        }
        let iv_next = latch_phi_sources[iv_phi_idx];
        let mut iv_step_ok = false;
        let mut local_consts: HashMap<Reg, u64> = u64_consts_local.clone();
        for step in &steps {
            if let ScalarBodyStep::Op(bi, oi) = *step {
                match &func.blocks[bi].operations[oi] {
                    Op::Const { dest, value: celc_mir::sum_layout::Value::U64(v) } => {
                        local_consts.insert(*dest, *v);
                    }
                    Op::Binary { dest, op: celc_mir::nested::Binary::Add, left, right }
                        if *dest == iv_next
                            && ((*left == iv_phi && local_consts.get(right) == Some(&1))
                                || (*right == iv_phi && local_consts.get(left) == Some(&1))) =>
                    {
                        iv_step_ok = true;
                        proven_no_ovf.insert(*dest);
                    }
                    _ => {}
                }
            }
        }
        if !iv_step_ok {
            return None;
        }
        // Detect affine mod-2^k recurrences: dest = ((phi * a + c) & mask) where mask = 2^k - 1
        let mut mul_map: HashMap<Reg, (Reg, u64)> = HashMap::new();
        let mut add_map: HashMap<Reg, (Reg, u64)> = HashMap::new();
        let mut and_map: HashMap<Reg, (Reg, u64)> = HashMap::new();
        for step in &steps {
            if let ScalarBodyStep::Op(bi, oi) = *step {
                match &func.blocks[bi].operations[oi] {
                    Op::Binary { dest, op: celc_mir::nested::Binary::Multiply, left, right } => {
                        if let Some(&a) = local_consts.get(right) { mul_map.insert(*dest, (*left, a)); }
                        else if let Some(&a) = local_consts.get(left) { mul_map.insert(*dest, (*right, a)); }
                    }
                    Op::Binary { dest, op: celc_mir::nested::Binary::Add, left, right } => {
                        if let Some(&c) = local_consts.get(right) { add_map.insert(*dest, (*left, c)); }
                        else if let Some(&c) = local_consts.get(left) { add_map.insert(*dest, (*right, c)); }
                    }
                    Op::Binary { dest, op: celc_mir::nested::Binary::Bits(celc_parser::bitwise::Bitwise::And), left, right } => {
                        if let Some(&m) = local_consts.get(right) { and_map.insert(*dest, (*left, m)); }
                        else if let Some(&m) = local_consts.get(left) { and_map.insert(*dest, (*right, m)); }
                    }
                    _ => {}
                }
            }
        }
        let mut affine_recs = Vec::new();
        for (pi, (phi_reg, _)) in phis.iter().enumerate() {
            let src_reg = latch_phi_sources[pi];
            if let Some(&(add_reg, mask)) = and_map.get(&src_reg) {
                if mask > 0 && (mask & (mask.wrapping_add(1))) == 0 {
                    if let Some(&(mul_reg, c)) = add_map.get(&add_reg) {
                        if let Some(&(base, a)) = mul_map.get(&mul_reg) {
                            if base == *phi_reg {
                                affine_recs.push(AffineRecurrence {
                                    phi_reg: *phi_reg,
                                    dest_reg: src_reg,
                                    a,
                                    c,
                                    mask,
                                });
                            }
                        }
                    }
                }
            }
        }
        // Detect unsigned associative sum reductions (`acc_next = acc_phi + term`) to break
        // serial 4-iteration dependency chains into `(acc_0 + ((t0 + t1) + (t2 + t3)))`.
        let mut step_use_counts: HashMap<Reg, usize> = HashMap::new();
        let mut add_use = |r: Reg| { *step_use_counts.entry(r).or_insert(0) += 1; };
        for step in &steps {
            match step {
                ScalarBodyStep::IndexRead { source, index, .. } => {
                    add_use(*source);
                    add_use(*index);
                }
                ScalarBodyStep::InlineScalarCall { args, .. } => {
                    for &a in args { add_use(a); }
                }
                ScalarBodyStep::Op(bi, oi) => {
                    for r in celc_mir::nested::operand_iter(&func.blocks[*bi].operations[*oi]) {
                        add_use(r);
                    }
                }
                ScalarBodyStep::Select2 { pre_ops, cond, cond2, yes_ops, no_ops, join_phis, .. } => {
                    for &(bi, oi) in pre_ops.iter().chain(yes_ops.iter()).chain(no_ops.iter()) {
                        for r in celc_mir::nested::operand_iter(&func.blocks[bi].operations[oi]) {
                            add_use(r);
                        }
                    }
                    add_use(*cond);
                    if let Some((c2, _)) = cond2 { add_use(*c2); }
                    for &(_, yr, nr) in join_phis {
                        add_use(yr);
                        add_use(nr);
                    }
                }
            }
        }
        for &lr in &latch_phi_sources {
            add_use(lr);
        }
        let mut tree_reductions = Vec::new();
        for (pi, &(phi_reg, _)) in phis.iter().enumerate() {
            if pi == iv_phi_idx
                || func.kinds[phi_reg.0] != ValueShape::U64
                || affine_recs.iter().any(|ar| ar.phi_reg == phi_reg)
            {
                continue;
            }
            let acc_next = latch_phi_sources[pi];
            if step_use_counts.get(&phi_reg).copied().unwrap_or(0) != 1
                || step_use_counts.get(&acc_next).copied().unwrap_or(0) != 1
            {
                continue;
            }
            for step in &steps {
                if let ScalarBodyStep::Op(bi, oi) = *step {
                    if let Op::Binary { dest, op: celc_mir::nested::Binary::Add, left, right } =
                        &func.blocks[bi].operations[oi]
                    {
                        if *dest == acc_next {
                            let term_opt = if *left == phi_reg && *right != phi_reg {
                                Some(*right)
                            } else if *right == phi_reg && *left != phi_reg {
                                Some(*left)
                            } else {
                                None
                            };
                            if let Some(term_reg) = term_opt {
                                tree_reductions.push(TreeReduction {
                                    phi_idx: pi,
                                    phi_reg,
                                    add_dest: acc_next,
                                    term_reg,
                                    proven_safe: proven_no_ovf.contains(&acc_next),
                                });
                            }
                            break;
                        }
                    }
                }
            }
        }

        if need_limit_small_guard {
            if let UnrollLimit::InvariantReg(lim_r) = unroll_limit {
                if !small_u64_guards.contains(&lim_r) {
                    small_u64_guards.push(lim_r);
                }
            }
        }
        let max_iter_cost = iter_cost.checked_add(max_extra_cost)?;
        Some(UnrolledScalarLoop {
            iv_phi_idx,
            limit: unroll_limit,
            iter_cost,
            max_iter_cost,
            steps,
            latch_phi_sources,
            affine_recs,
            tree_reductions,
            proven_no_ovf,
            indexed_sources,
            indexed_checks,
            small_u64_guards,
            inline_leaves,
        })
    }

    fn analyze_vector_update_loop(
        func: &Function,
        h: usize,
        max_rpo: usize,
        loop_set: &std::collections::HashSet<usize>,
        rpo_pos: &[usize],
        def_rpo: &[usize],
        all_preds: &[Vec<usize>],
        block_phis: &[Vec<(Reg, Vec<(MirBlock, Reg)>)>],
        costs: &[u64],
        safe_ops: &std::collections::HashSet<Reg>,
        invariants: &[Reg],
        vector_plan: Option<&VectorPlan>,
    ) -> Option<VectorUpdateLoop> {
        let vplan = vector_plan?;
        let h_pos = rpo_pos[h];
        let phis = &block_phis[h];
        if phis.len() < 2 || phis.len() > 6 {
            return None;
        }
        let mut vec_phi_idx = None;
        let mut elem_kind = None;
        for (pi, (d, srcs)) in phis.iter().enumerate() {
            let is_trivial_self_phi = ShapeLayout::of(&func.kinds[d.0]).is_some_and(|l| l.slots.len() == 1) && {
                let mut init_r: Option<Reg> = None;
                let mut ok_self = true;
                for &(_, s) in srcs {
                    if s == *d {
                        continue;
                    }
                    if def_rpo[s.0] >= h_pos {
                        ok_self = false;
                        break;
                    }
                    match init_r {
                        None => init_r = Some(s),
                        Some(p) if p == s => {}
                        Some(_) => {
                            ok_self = false;
                            break;
                        }
                    }
                }
                ok_self && init_r.is_some()
            };
            if is_trivial_self_phi && !matches!(func.kinds[d.0], ValueShape::U64 | ValueShape::Bool | ValueShape::Float(celc_mir::sum_layout::FloatKind::F64)) {
                continue;
            }
            match &func.kinds[d.0] {
                ValueShape::U64 | ValueShape::Bool | ValueShape::Float(celc_mir::sum_layout::FloatKind::F64) => {}
                ValueShape::Vector(inner) => {
                    if vec_phi_idx.is_some() {
                        return None;
                    }
                    let ek = if **inner == ValueShape::U64 {
                        VecUpdateElemKind::U64
                    } else if **inner == ValueShape::Float(celc_mir::sum_layout::FloatKind::F64) {
                        VecUpdateElemKind::F64
                    } else {
                        VecUpdateElemKind::FlatU64Struct(flat_u64_struct_arity(inner)? as u8)
                    };
                    vec_phi_idx = Some(pi);
                    elem_kind = Some(ek);
                }
                _ => return None,
            }
        }
        let vec_phi_idx = vec_phi_idx?;
        let elem_kind = elem_kind?;
        let vec_phi_reg = phis[vec_phi_idx].0;
        let h_non_phi: Vec<&Op> = func.blocks[h]
            .operations
            .iter()
            .filter(|op| !matches!(op, Op::Phi { .. }))
            .collect();
        let (cond_reg, iv_phi, vu_limit) = match h_non_phi.as_slice() {
            [Op::Binary {
                dest: cond_reg,
                op: celc_mir::nested::Binary::Less,
                left: iv_phi,
                right: limit,
            }] => {
                if func.kinds[iv_phi.0] != ValueShape::U64 || func.kinds[limit.0] != ValueShape::U64 {
                    return None;
                }
                if def_rpo[limit.0] >= h_pos || !invariants.contains(limit) {
                    return None;
                }
                (*cond_reg, *iv_phi, VecUpdateLimit::InvariantReg(*limit))
            }
            [Op::Len { dest: len_d, source: seq }, Op::Binary {
                dest: cond_reg,
                op: celc_mir::nested::Binary::Less,
                left: iv_phi,
                right: limit,
            }] if len_d == limit && *seq == vec_phi_reg => {
                if func.kinds[iv_phi.0] != ValueShape::U64 || func.kinds[limit.0] != ValueShape::U64 {
                    return None;
                }
                (*cond_reg, *iv_phi, VecUpdateLimit::PhiVecLen)
            }
            _ => return None,
        };
        let iv_phi_idx = phis.iter().position(|(d, _)| *d == iv_phi)?;
        let Some(Exit::Branch { condition, yes: body_start, no: exit_blk }) = func.blocks[h].exit else {
            return None;
        };
        if condition != cond_reg || loop_set.contains(&exit_blk.0) {
            return None;
        }
        let back_preds: Vec<usize> = all_preds[h]
            .iter()
            .copied()
            .filter(|&p| rpo_pos[p] >= h_pos && rpo_pos[p] <= max_rpo)
            .collect();
        if back_preds.len() != 1 || body_start.0 != back_preds[0] {
            return None;
        }
        let cur = body_start.0;
        if all_preds[cur].len() != 1 || func.blocks[cur].exit != Some(Exit::Jump(MirBlock(h))) {
            return None;
        }
        let blk = &func.blocks[cur];
        let iter_cost = costs[h].checked_add(costs[cur])?;
        if iter_cost == 0 {
            return None;
        }
        let mut read_elem_reg: Option<Reg> = None;
        let mut write_info: Option<(Reg, Reg)> = None;
        let mut steps = Vec::new();
        let mut u64_consts_local: HashMap<Reg, u64> = HashMap::new();
        let mut proven_no_ovf = safe_ops.clone();
        // Track per-slot provenance for flat struct elements (`Some(orig_slot)` if untouched from `read_elem_reg`).
        let arity = match elem_kind {
            VecUpdateElemKind::U64 | VecUpdateElemKind::F64 => 1usize,
            VecUpdateElemKind::FlatU64Struct(a) => a as usize,
        };
        let mut struct_origin: HashMap<Reg, Vec<Option<usize>>> = HashMap::new();
        let mut load_slot_mask: u8 = 0;

        for (oi, op) in blk.operations.iter().enumerate() {
            if matches!(op, Op::Phi { .. }) {
                continue;
            }
            if let Op::Index { dest, source, index } = op {
                if write_info.is_some() || *source != vec_phi_reg || *index != iv_phi {
                    return None;
                }
                if read_elem_reg.is_some() {
                    let used_later = blk.operations[oi + 1..]
                        .iter()
                        .any(|later| celc_mir::nested::operand_iter(later).any(|r| r == *dest));
                    if !used_later {
                        continue;
                    }
                    return None;
                }
                read_elem_reg = Some(*dest);
                if matches!(elem_kind, VecUpdateElemKind::FlatU64Struct(_)) {
                    struct_origin.insert(*dest, (0..arity).map(Some).collect());
                } else {
                    load_slot_mask = 1;
                }
                continue;
            }
            if let Op::WithIndex { dest, source, index, value } = op {
                if write_info.is_some()
                    || *source != vec_phi_reg
                    || *index != iv_phi
                    || !vplan.moves_update_source(cur, oi)
                {
                    return None;
                }
                write_info = Some((*dest, *value));
                continue;
            }
            if celc_mir::nested::operand_iter(op).any(|r| r == vec_phi_reg || write_info.is_some_and(|(wd, _)| r == wd)) {
                return None;
            }
            if !is_unroll_scalar_op_ext(func, op, safe_ops, true) {
                return None;
            }
            match op {
                Op::Const { dest, value: celc_mir::sum_layout::Value::U64(v) } => {
                    u64_consts_local.insert(*dest, *v);
                }
                Op::Clone { dest, source } => {
                    if let Some(&c) = u64_consts_local.get(source) {
                        u64_consts_local.insert(*dest, c);
                    }
                    if let Some(orig) = struct_origin.get(source).cloned() {
                        struct_origin.insert(*dest, orig);
                    }
                }
                Op::Field { source, index, .. } => {
                    if let Some(orig) = struct_origin.get(source) {
                        if let Some(Some(slot_i)) = orig.get(*index) {
                            load_slot_mask |= 1u8 << (*slot_i as u8);
                        }
                    }
                }
                Op::WithField { dest, source, index, .. } => {
                    let mut orig = struct_origin
                        .get(source)
                        .cloned()
                        .unwrap_or_else(|| vec![None; arity]);
                    orig[*index] = None;
                    struct_origin.insert(*dest, orig);
                }
                Op::Record { dest, .. } => {
                    struct_origin.insert(*dest, vec![None; arity]);
                }
                _ => {}
            }
            steps.push((cur, oi));
            if steps.len() > 24 {
                return None;
            }
        }
        let (write_dest, write_val_reg) = write_info?;
        let mut latch_phi_sources = Vec::with_capacity(phis.len());
        for (_, srcs) in phis {
            let sr = srcs.iter().find(|&&(b, _)| b.0 == cur).map(|&(_, r)| r)?;
            latch_phi_sources.push(sr);
        }
        if latch_phi_sources[vec_phi_idx] != write_dest {
            return None;
        }
        for (pi, &sr) in latch_phi_sources.iter().enumerate() {
            if pi != vec_phi_idx && (sr == vec_phi_reg || sr == write_dest) {
                return None;
            }
        }
        let iv_next = latch_phi_sources[iv_phi_idx];
        let mut iv_step_ok = false;
        for &(bi, oi) in &steps {
            if let Op::Binary { dest, op: celc_mir::nested::Binary::Add, left, right } =
                &func.blocks[bi].operations[oi]
            {
                if *dest == iv_next
                    && ((*left == iv_phi && u64_consts_local.get(right) == Some(&1))
                        || (*right == iv_phi && u64_consts_local.get(left) == Some(&1)))
                {
                    iv_step_ok = true;
                    proven_no_ovf.insert(*dest);
                }
            }
        }
        if !iv_step_ok {
            return None;
        }
        let store_slot_mask: u8 = if let VecUpdateElemKind::FlatU64Struct(_) = elem_kind {
            if let Some(orig) = struct_origin.get(&write_val_reg) {
                let mut sm = 0u8;
                for (si, &o) in orig.iter().enumerate() {
                    if o != Some(si) {
                        sm |= 1u8 << (si as u8);
                        if let Some(src_si) = o {
                            load_slot_mask |= 1u8 << (src_si as u8);
                        }
                    }
                }
                sm
            } else {
                ((1u16 << arity) - 1) as u8
            }
        } else {
            1u8
        };

        Some(VectorUpdateLoop {
            iv_phi_idx,
            vec_phi_idx,
            limit: vu_limit,
            elem_kind,
            iter_cost,
            read_elem_reg,
            load_slot_mask,
            store_slot_mask,
            write_val_reg,
            steps,
            latch_phi_sources,
            proven_no_ovf,
        })
    }
    fn analyze_binary_push_loop(
        func: &Function,
        h: usize,
        max_rpo: usize,
        loop_set: &std::collections::HashSet<usize>,
        rpo_pos: &[usize],
        def_rpo: &[usize],
        all_preds: &[Vec<usize>],
        block_phis: &[Vec<(Reg, Vec<(MirBlock, Reg)>)>],
        costs: &[u64],
        safe_ops: &std::collections::HashSet<Reg>,
        invariants: &[Reg],
        vector_plan: Option<&VectorPlan>,
        u64_ranges: &super::branches::U64RangeInfo,
    ) -> Option<BinaryPushLoop> {
        let vplan = vector_plan?;
        let h_pos = rpo_pos[h];
        let phis = &block_phis[h];
        if phis.len() < 2 || phis.len() > 6 {
            return None;
        }
        let mut bin_phi_idx = None;
        for (pi, (d, _)) in phis.iter().enumerate() {
            match func.kinds[d.0] {
                ValueShape::U64 | ValueShape::Bool => {}
                ValueShape::Binary => {
                    if bin_phi_idx.is_some() {
                        return None;
                    }
                    bin_phi_idx = Some(pi);
                }
                _ => return None,
            }
        }
        let bin_phi_idx = bin_phi_idx?;
        let bin_phi_reg = phis[bin_phi_idx].0;
        let mut h_non_phi = func.blocks[h]
            .operations
            .iter()
            .filter(|op| !matches!(op, Op::Phi { .. }));
        let Op::Binary {
            dest: cond_reg,
            op: celc_mir::nested::Binary::Less,
            left: iv_phi,
            right: limit,
        } = h_non_phi.next()?
        else {
            return None;
        };
        if h_non_phi.next().is_some() {
            return None;
        }
        if func.kinds[iv_phi.0] != ValueShape::U64 || func.kinds[limit.0] != ValueShape::U64 {
            return None;
        }
        let iv_phi_idx = phis.iter().position(|(d, _)| d == iv_phi)?;
        if def_rpo[limit.0] >= h_pos || !invariants.contains(limit) {
            return None;
        }
        let Some(Exit::Branch { condition, yes: body_start, no: exit_blk }) = func.blocks[h].exit else {
            return None;
        };
        if condition != *cond_reg || rpo_pos[body_start.0] <= h_pos || rpo_pos[body_start.0] > max_rpo || loop_set.contains(&exit_blk.0) {
            return None;
        }
        let back_preds: Vec<usize> = all_preds[h]
            .iter()
            .copied()
            .filter(|&p| rpo_pos[p] >= h_pos && rpo_pos[p] <= max_rpo)
            .collect();
        if back_preds.len() != 1 {
            return None;
        }
        let latch = back_preds[0];
        let mut cur_bin = bin_phi_reg;
        let mut push_count = 0usize;
        let mut bytes_proven_u8 = true;
        let mut steps = Vec::new();
        let mut iter_cost = costs[h];
        let mut cur = body_start.0;
        let mut visited_count = 0usize;
        let mut u64_consts_local: HashMap<Reg, u64> = HashMap::new();
        let mut max_u128: HashMap<Reg, u128> = HashMap::new();
        let mut guard_deps: HashMap<Reg, Vec<Reg>> = HashMap::new();
        const SMALL_GUARD: u128 = 1u128 << 24;
        max_u128.insert(*iv_phi, SMALL_GUARD);
        for &inv in invariants {
            if func.kinds[inv.0] == ValueShape::U64 {
                max_u128.insert(inv, SMALL_GUARD);
                guard_deps.insert(inv, vec![inv]);
            }
        }
        let mut small_u64_guards: Vec<Reg> = Vec::new();
        let mut need_limit_small_guard = false;
        loop {
            visited_count += 1;
            if visited_count > 6 {
                return None;
            }
            let blk = &func.blocks[cur];
            iter_cost = iter_cost.checked_add(costs[cur])?;
            for (oi, op) in blk.operations.iter().enumerate() {
                if matches!(op, Op::Phi { .. }) {
                    continue;
                }
                if let Op::BinaryPush { dest, source, value } = op {
                    if *source != cur_bin
                        || func.kinds[value.0] != ValueShape::U64
                        || !vplan.moves_update_source(cur, oi)
                    {
                        return None;
                    }
                    push_count += 1;
                    if push_count > 2 {
                        return None;
                    }
                    let static_u8_ok = u64_ranges
                        .regs
                        .get(value.0)
                        .copied()
                        .flatten()
                        .is_some_and(|(_, hi)| hi <= 255);
                    if !static_u8_ok {
                        if max_u128.get(value).is_some_and(|&m| m <= 255) {
                            need_limit_small_guard = true;
                            if let Some(deps) = guard_deps.get(value) {
                                for &d in deps {
                                    if !small_u64_guards.contains(&d) {
                                        small_u64_guards.push(d);
                                    }
                                }
                            }
                        } else {
                            bytes_proven_u8 = false;
                        }
                    }
                    cur_bin = *dest;
                    steps.push((cur, oi, Some(*value)));
                    continue;
                }
                let mut op_ok = is_unroll_scalar_op(func, op, safe_ops);
                if !op_ok {
                    if let Op::Binary { dest, op: bop, left, right } = op {
                        if matches!(bop, celc_mir::nested::Binary::Divide | celc_mir::nested::Binary::Remainder)
                            && func.kinds[dest.0] == ValueShape::U64
                            && func.kinds[left.0] == ValueShape::U64
                            && func.kinds[right.0] == ValueShape::U64
                            && u64_consts_local.get(right).is_some_and(|&k| k > 0)
                        {
                            op_ok = true;
                        }
                        if !op_ok && func.kinds[dest.0] == ValueShape::U64
                            && func.kinds[left.0] == ValueShape::U64
                            && func.kinds[right.0] == ValueShape::U64
                        {
                            if let (Some(&lm), Some(&rm)) = (max_u128.get(left), max_u128.get(right)) {
                                let bound = match bop {
                                    celc_mir::nested::Binary::Add => lm.checked_add(rm),
                                    celc_mir::nested::Binary::Multiply => lm.checked_mul(rm),
                                    _ => None,
                                };
                                if let Some(b) = bound {
                                    if b <= u64::MAX as u128 {
                                        op_ok = true;
                                        need_limit_small_guard = true;
                                        let mut merged_deps: Vec<Reg> = Vec::new();
                                        for &r in &[left, right] {
                                            if let Some(deps) = guard_deps.get(r) {
                                                for &d in deps {
                                                    if !small_u64_guards.contains(&d) {
                                                        small_u64_guards.push(d);
                                                    }
                                                    if !merged_deps.contains(&d) {
                                                        merged_deps.push(d);
                                                    }
                                                }
                                            }
                                        }
                                        if !merged_deps.is_empty() {
                                            guard_deps.insert(*dest, merged_deps);
                                        }
                                        max_u128.insert(*dest, b);
                                    }
                                }
                            }
                        }
                    }
                }
                if !op_ok {
                    return None;
                }
                match op {
                    Op::Const { dest, value: celc_mir::sum_layout::Value::U64(v) } => {
                        u64_consts_local.insert(*dest, *v);
                        max_u128.insert(*dest, *v as u128);
                    }
                    Op::Clone { dest, source } => {
                        if let Some(&c) = u64_consts_local.get(source) {
                            u64_consts_local.insert(*dest, c);
                        }
                        if let Some(&m) = max_u128.get(source) {
                            max_u128.insert(*dest, m);
                        }
                        if let Some(deps) = guard_deps.get(source).cloned() {
                            guard_deps.insert(*dest, deps);
                        }
                    }
                    Op::Binary { dest, op: bop, left, right } => {
                        match bop {
                            celc_mir::nested::Binary::Remainder => {
                                if let Some(&k) = u64_consts_local.get(right) {
                                    if k > 0 { max_u128.insert(*dest, (k - 1) as u128); }
                                }
                            }
                            celc_mir::nested::Binary::Divide => {
                                if let (Some(&lm), Some(&k)) = (max_u128.get(left), u64_consts_local.get(right)) {
                                    if k > 0 {
                                        max_u128.insert(*dest, lm / (k as u128));
                                        if let Some(deps) = guard_deps.get(left).cloned() {
                                            guard_deps.insert(*dest, deps);
                                        }
                                    }
                                }
                            }
                            celc_mir::nested::Binary::Bits(celc_parser::bitwise::Bitwise::And) => {
                                if let Some(&k) = u64_consts_local.get(right) {
                                    max_u128.insert(*dest, k as u128);
                                } else if let Some(&k) = u64_consts_local.get(left) {
                                    max_u128.insert(*dest, k as u128);
                                }
                            }
                            celc_mir::nested::Binary::Add => {
                                if let (Some(&lm), Some(&rm)) = (max_u128.get(left), max_u128.get(right)) {
                                    if let Some(m) = lm.checked_add(rm) {
                                        if m <= u64::MAX as u128 {
                                            max_u128.insert(*dest, m);
                                            let mut deps = guard_deps.get(left).cloned().unwrap_or_default();
                                            if let Some(rdeps) = guard_deps.get(right) {
                                                for &d in rdeps { if !deps.contains(&d) { deps.push(d); } }
                                            }
                                            if !deps.is_empty() { guard_deps.insert(*dest, deps); }
                                        }
                                    }
                                }
                            }
                            celc_mir::nested::Binary::Multiply => {
                                if let (Some(&lm), Some(&rm)) = (max_u128.get(left), max_u128.get(right)) {
                                    if let Some(m) = lm.checked_mul(rm) {
                                        if m <= u64::MAX as u128 {
                                            max_u128.insert(*dest, m);
                                            let mut deps = guard_deps.get(left).cloned().unwrap_or_default();
                                            if let Some(rdeps) = guard_deps.get(right) {
                                                for &d in rdeps { if !deps.contains(&d) { deps.push(d); } }
                                            }
                                            if !deps.is_empty() { guard_deps.insert(*dest, deps); }
                                        }
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                    _ => {}
                }
                steps.push((cur, oi, None));
                if steps.len() > 28 {
                    return None;
                }
            }
            if cur == latch {
                if blk.exit != Some(Exit::Jump(MirBlock(h))) {
                    return None;
                }
                break;
            }
            match blk.exit {
                Some(Exit::Jump(next)) if rpo_pos[next.0] > rpo_pos[cur] && rpo_pos[next.0] <= max_rpo && all_preds[next.0].len() == 1 => {
                    cur = next.0;
                }
                _ => return None,
            }
        }
        if push_count == 0 || iter_cost == 0 {
            return None;
        }
        let mut latch_phi_sources = Vec::with_capacity(phis.len());
        for (_, srcs) in phis {
            let src = srcs.iter().find(|&&(b, _)| b.0 == latch).map(|&(_, r)| r)?;
            latch_phi_sources.push(src);
        }
        if latch_phi_sources[bin_phi_idx] != cur_bin {
            return None;
        }
        // Verify iv increments by +1
        let iv_next = latch_phi_sources[iv_phi_idx];
        let mut iv_step_ok = false;
        for &(bi, oi, bp) in &steps {
            if bp.is_none() {
                if let Op::Binary { dest, op: celc_mir::nested::Binary::Add, left, right } = &func.blocks[bi].operations[oi] {
                    if *dest == iv_next
                        && ((*left == *iv_phi && u64_consts_local.get(right) == Some(&1))
                            || (*right == *iv_phi && u64_consts_local.get(left) == Some(&1)))
                    {
                        iv_step_ok = true;
                    }
                }
            }
        }
        if !iv_step_ok {
            return None;
        }
        if need_limit_small_guard && !small_u64_guards.contains(limit) {
            small_u64_guards.push(*limit);
        }
        Some(BinaryPushLoop {
            iv_phi_idx,
            bin_phi_idx,
            limit: *limit,
            iter_cost,
            steps,
            push_count,
            latch_phi_sources,
            small_u64_guards,
            bytes_proven_u8,
        })
    }
    #[allow(clippy::too_many_arguments)]
    fn emit_unroll_scalar_op_ext(
        builder: &mut FunctionBuilder,
        func: &Function,
        op: &Op,
        vals: &mut HashMap<Reg, ClifVal>,
        struct_vals: &mut HashMap<Reg, Vec<ClifVal>>,
        consts: &mut HashMap<Reg, u64>,
        u64_ranges: &super::branches::U64RangeInfo,
        proven_no_ovf: &std::collections::HashSet<Reg>,
        taken_mask: Option<ClifVal>,
        batch_ovf: &mut Option<ClifVal>,
    ) {
        match op {
            Op::Const { dest, value } => match value {
                celc_mir::sum_layout::Value::U64(n) => {
                    vals.insert(*dest, builder.ins().iconst(types::I64, *n as i64));
                    consts.insert(*dest, *n);
                }
                celc_mir::sum_layout::Value::Bool(b) => {
                    vals.insert(*dest, builder.ins().iconst(types::I8, i64::from(*b)));
                }
                celc_mir::sum_layout::Value::Float(celc_mir::sum_layout::FloatValue::F64(bits)) => {
                    vals.insert(*dest, builder.ins().f64const(f64::from_bits(*bits)));
                }
                _ => unreachable!(),
            },
            Op::Clone { dest, source } => {
                if let Some(sv) = struct_vals.get(source).cloned() {
                    struct_vals.insert(*dest, sv);
                } else {
                    vals.insert(*dest, vals[source]);
                    if let Some(&c) = consts.get(source) {
                        consts.insert(*dest, c);
                    }
                }
            }
            Op::Field { dest, source, index } => {
                vals.insert(*dest, struct_vals[source][*index]);
            }
            Op::Record { dest, fields } => {
                let sv: Vec<ClifVal> = fields.iter().map(|r| vals[r]).collect();
                struct_vals.insert(*dest, sv);
            }
            Op::WithField { dest, source, index, value } => {
                let mut sv = struct_vals[source].clone();
                sv[*index] = vals[value];
                struct_vals.insert(*dest, sv);
            }
            Op::Unary { dest, op: uop, value } => {
                let v = vals[value];
                let out = match uop {
                    celc_mir::nested::Unary::Not => builder.ins().bxor_imm(v, 1),
                    celc_mir::nested::Unary::BitNot => builder.ins().bnot(v),
                    celc_mir::nested::Unary::Neg => builder.ins().fneg(v),
                    _ => unreachable!(),
                };
                vals.insert(*dest, out);
            }
            Op::Equal { dest, left, right } => {
                let out = if matches!(func.kinds[left.0], ValueShape::Float(_)) {
                    builder.ins().fcmp(
                        cranelift_codegen::ir::condcodes::FloatCC::Equal,
                        vals[left],
                        vals[right],
                    )
                } else {
                    builder.ins().icmp(IntCC::Equal, vals[left], vals[right])
                };
                vals.insert(*dest, out);
            }
            Op::Binary { dest, op: bop, left, right } => {
                let a = vals[left];
                let b = vals[right];
                if matches!(func.kinds[left.0], ValueShape::Float(_)) {
                    let out = match bop {
                        celc_mir::nested::Binary::Add => builder.ins().fadd(a, b),
                        celc_mir::nested::Binary::Subtract => builder.ins().fsub(a, b),
                        celc_mir::nested::Binary::Multiply => builder.ins().fmul(a, b),
                        celc_mir::nested::Binary::Divide => builder.ins().fdiv(a, b),
                        celc_mir::nested::Binary::Less => builder.ins().fcmp(
                            cranelift_codegen::ir::condcodes::FloatCC::LessThan,
                            a,
                            b,
                        ),
                        celc_mir::nested::Binary::LessEqual => builder.ins().fcmp(
                            cranelift_codegen::ir::condcodes::FloatCC::LessThanOrEqual,
                            a,
                            b,
                        ),
                        celc_mir::nested::Binary::Greater => builder.ins().fcmp(
                            cranelift_codegen::ir::condcodes::FloatCC::GreaterThan,
                            a,
                            b,
                        ),
                        celc_mir::nested::Binary::GreaterEqual => builder.ins().fcmp(
                            cranelift_codegen::ir::condcodes::FloatCC::GreaterThanOrEqual,
                            a,
                            b,
                        ),
                        celc_mir::nested::Binary::NotEqual => builder.ins().fcmp(
                            cranelift_codegen::ir::condcodes::FloatCC::NotEqual,
                            a,
                            b,
                        ),
                        _ => unreachable!(),
                    };
                    vals.insert(*dest, out);
                    return;
                }
                #[inline(always)]
                fn record_ovf_flag(
                    builder: &mut FunctionBuilder,
                    taken_mask: Option<ClifVal>,
                    batch_ovf: &mut Option<ClifVal>,
                    ov: ClifVal,
                ) {
                    let masked = match taken_mask {
                        Some(m) => builder.ins().band(m, ov),
                        None => ov,
                    };
                    *batch_ovf = Some(match *batch_ovf {
                        Some(prev) => builder.ins().bor(prev, masked),
                        None => masked,
                    });
                }
                let out = match bop {
                    celc_mir::nested::Binary::Add => {
                        if proven_no_ovf.contains(dest) {
                            builder.ins().iadd(a, b)
                        } else {
                            let (res, ov) = builder.ins().uadd_overflow(a, b);
                            record_ovf_flag(builder, taken_mask, batch_ovf, ov);
                            res
                        }
                    }
                    celc_mir::nested::Binary::Subtract => {
                        if proven_no_ovf.contains(dest) {
                            builder.ins().isub(a, b)
                        } else {
                            let (res, ov) = builder.ins().usub_overflow(a, b);
                            record_ovf_flag(builder, taken_mask, batch_ovf, ov);
                            res
                        }
                    }
                    celc_mir::nested::Binary::Multiply => {
                        if proven_no_ovf.contains(dest) {
                            builder.ins().imul(a, b)
                        } else {
                            let (res, ov) = builder.ins().umul_overflow(a, b);
                            record_ovf_flag(builder, taken_mask, batch_ovf, ov);
                            res
                        }
                    }
                    celc_mir::nested::Binary::Divide | celc_mir::nested::Binary::Remainder => {
                        let fits_u32 = u64_ranges
                            .regs
                            .get(left.0)
                            .copied()
                            .flatten()
                            .is_some_and(|(_, hi)| hi <= u64::from(u32::MAX))
                            && u64_ranges
                                .regs
                                .get(right.0)
                                .copied()
                                .flatten()
                                .is_some_and(|(_, hi)| hi <= u64::from(u32::MAX));
                        if fits_u32 && consts.get(right).is_none() {
                            let a32 = builder.ins().ireduce(types::I32, a);
                            let b32 = builder.ins().ireduce(types::I32, b);
                            let r32 = if *bop == celc_mir::nested::Binary::Divide {
                                builder.ins().udiv(a32, b32)
                            } else {
                                builder.ins().urem(a32, b32)
                            };
                            builder.ins().uextend(types::I64, r32)
                        } else {
                            super::ops::lower_unchecked_u64_div_rem(
                                builder,
                                *bop,
                                a,
                                b,
                                consts.get(right).copied(),
                            )
                        }
                    }
                    celc_mir::nested::Binary::Bits(celc_parser::bitwise::Bitwise::And) => {
                        builder.ins().band(a, b)
                    }
                    celc_mir::nested::Binary::Bits(celc_parser::bitwise::Bitwise::Or) => {
                        builder.ins().bor(a, b)
                    }
                    celc_mir::nested::Binary::Bits(celc_parser::bitwise::Bitwise::Xor) => {
                        builder.ins().bxor(a, b)
                    }
                    celc_mir::nested::Binary::Bits(celc_parser::bitwise::Bitwise::Left) => {
                        builder.ins().ishl(a, b)
                    }
                    celc_mir::nested::Binary::Bits(celc_parser::bitwise::Bitwise::Right) => {
                        builder.ins().ushr(a, b)
                    }
                    celc_mir::nested::Binary::Less => {
                        builder.ins().icmp(IntCC::UnsignedLessThan, a, b)
                    }
                    celc_mir::nested::Binary::LessEqual => {
                        builder.ins().icmp(IntCC::UnsignedLessThanOrEqual, a, b)
                    }
                    celc_mir::nested::Binary::Greater => {
                        builder.ins().icmp(IntCC::UnsignedGreaterThan, a, b)
                    }
                    celc_mir::nested::Binary::GreaterEqual => {
                        builder.ins().icmp(IntCC::UnsignedGreaterThanOrEqual, a, b)
                    }
                    celc_mir::nested::Binary::NotEqual => {
                        builder.ins().icmp(IntCC::NotEqual, a, b)
                    }
                };
                vals.insert(*dest, out);
            }
            _ => unreachable!(),
        }
        let _ = func;
    }
    #[inline]
    fn emit_unroll_scalar_op(
        builder: &mut FunctionBuilder,
        func: &Function,
        op: &Op,
        vals: &mut HashMap<Reg, ClifVal>,
        consts: &mut HashMap<Reg, u64>,
        u64_ranges: &super::branches::U64RangeInfo,
    ) {
        let all_safe: std::collections::HashSet<Reg> =
            celc_mir::nested::defined_register_iter(op).collect();
        let mut dummy_structs = HashMap::new();
        let mut dummy_ovf = None;
        emit_unroll_scalar_op_ext(
            builder,
            func,
            op,
            vals,
            &mut dummy_structs,
            consts,
            u64_ranges,
            &all_safe,
            None,
            &mut dummy_ovf,
        );
    }
    struct BackwardScanLoop {
        vec_reg: Reg,
        key_reg: Reg,
        cmp_cc: IntCC,
    }
    struct SplitLoopInfo {
        outer_header: Block,
        inner_header: Block,
        unroll_check: Option<Block>,
        unroll_plan: Option<UnrolledScalarLoop>,
        vec_update_plan: Option<VectorUpdateLoop>,
        push_plan: Option<BinaryPushLoop>,
        scan_plan: Option<BackwardScanLoop>,
        loop_set: std::collections::HashSet<usize>,
        invariants: Vec<Reg>,
    }
    let mut def_rpo: Vec<usize> = vec![usize::MAX; func.kinds.len()];
    for &p_reg in &func.parameters {
        def_rpo[p_reg.0] = 0;
    }
    for (pos, &bi) in rpo.iter().enumerate() {
        for op in &func.blocks[bi].operations {
            for r in celc_mir::nested::defined_register_iter(op) {
                if def_rpo[r.0] == usize::MAX {
                    def_rpo[r.0] = pos;
                }
            }
        }
    }
    let mut split_loops: HashMap<usize, SplitLoopInfo> = HashMap::new();
    // First collect max back-edge RPO per candidate loop header.
    let mut max_back_rpo: HashMap<usize, usize> = HashMap::new();
    for (src_idx, blk) in func.blocks.iter().enumerate() {
        if let Some(Exit::Jump(target)) = blk.exit {
            let t = target.0;
            if t > 0
                && !selected[t]
                && !selected[src_idx]
                && needs_safepoint[t]
                && costs[t] != 0
                && rpo_pos[src_idx] != usize::MAX
                && rpo_pos[t] != usize::MAX
                && rpo_pos[src_idx] >= rpo_pos[t]
            {
                let entry = max_back_rpo.entry(t).or_insert(rpo_pos[src_idx]);
                if rpo_pos[src_idx] > *entry {
                    *entry = rpo_pos[src_idx];
                }
            }
        }
    }
    let mut all_preds: Vec<Vec<usize>> = vec![Vec::new(); func.blocks.len()];
    for (bi, blk) in func.blocks.iter().enumerate() {
        if let Some(ft) = blk.fault_target {
            all_preds[ft.0].push(bi);
        }
        match blk.exit {
            Some(Exit::Jump(tgt)) => all_preds[tgt.0].push(bi),
            Some(Exit::Branch { yes, no, .. }) => {
                all_preds[yes.0].push(bi);
                all_preds[no.0].push(bi);
            }
            _ => {}
        }
    }
    for (&t, &max_rpo) in &max_back_rpo {
        if has_fault_targets {
            break;
        }
        let t_pos = rpo_pos[t];
        // Compute exact natural loop blocks for header `t` (backward BFS from back-edges stopping at `t`)
        // so shared post-loop exit blocks that happen to sit between t_pos and max_rpo in RPO
        // do not falsely disqualify clean innermost loops (e.g. versioned fast loops).
        let mut loop_set: std::collections::HashSet<usize> = std::collections::HashSet::new();
        loop_set.insert(t);
        let mut bfs: std::collections::VecDeque<usize> = std::collections::VecDeque::new();
        for &pr in &all_preds[t] {
            if rpo_pos[pr] != usize::MAX
                && rpo_pos[pr] >= t_pos
                && rpo_pos[pr] <= max_rpo
                && loop_set.insert(pr)
            {
                bfs.push_back(pr);
            }
        }
        while let Some(b) = bfs.pop_front() {
            for &pr in &all_preds[b] {
                if loop_set.insert(pr) {
                    bfs.push_back(pr);
                }
            }
        }
        let mut loop_blocks: Vec<usize> = loop_set.iter().copied().collect();
        loop_blocks.sort_unstable_by_key(|&b| rpo_pos[b]);
        // Check if `loop_blocks` is a clean single-entry, call-free innermost loop
        // so we can promote loop-invariant scalar regs (I64/U64/Float/Bool) through
        // outer_header/sp_block/inner_header and eliminate all stack spills in the loop.
        let mut clean_structural = true;
        let mut has_call_in_loop = false;
        let mut used_invs: Vec<Reg> = Vec::new();
        let mut seen_inv: std::collections::HashSet<Reg> = std::collections::HashSet::new();
        for &bi in &loop_blocks {
            if rpo_pos[bi] < t_pos || rpo_pos[bi] > max_rpo {
                clean_structural = false;
                break;
            }
            if bi != t && max_back_rpo.contains_key(&bi) {
                clean_structural = false;
                break;
            }
            if bi != t {
                for &pr in &all_preds[bi] {
                    if !loop_set.contains(&pr) {
                        clean_structural = false;
                        break;
                    }
                }
                if !clean_structural { break; }
            }
            let blk = &func.blocks[bi];
            for op in &blk.operations {
                if matches!(op, Op::Call { .. } | Op::CallUnit { .. }) {
                    has_call_in_loop = true;
                }
                if matches!(op, Op::Phi { .. }) {
                    continue;
                }
                for r in celc_mir::nested::operand_iter(op) {
                    if def_rpo[r.0] < t_pos
                        && matches!(func.kinds[r.0], ValueShape::I64 | ValueShape::U64 | ValueShape::Float(_) | ValueShape::Bool)
                        && seen_inv.insert(r)
                    {
                        used_invs.push(r);
                    }
                }
            }
            match &blk.exit {
                Some(Exit::Return(r)) | Some(Exit::Branch { condition: r, .. })
                    if def_rpo[r.0] < t_pos
                        && matches!(func.kinds[r.0], ValueShape::I64 | ValueShape::U64 | ValueShape::Float(_) | ValueShape::Bool)
                        && seen_inv.insert(*r)
                    => {
                        used_invs.push(*r);
                    }
                _ => {}
            }
        }
        let clean_inner = clean_structural && !has_call_in_loop;
        let invariants = if clean_structural && used_invs.len() <= 8 { used_invs } else { Vec::new() };
        let outer_header = builder.create_block();
        let inner_header = builder.create_block();
        for (dest, _) in &block_phis[t] {
            let layout = ShapeLayout::of(&func.kinds[dest.0]).ok_or("unsupported phi shape")?;
            for ty in layout.slots {
                builder.append_block_param(outer_header, ty);
                builder.append_block_param(inner_header, ty);
            }
        }
        for &inv in &invariants {
            let layout = ShapeLayout::of(&func.kinds[inv.0]).ok_or("unsupported inv shape")?;
            for ty in layout.slots {
                builder.append_block_param(outer_header, ty);
                builder.append_block_param(inner_header, ty);
            }
        }
        let unroll_plan = if clean_structural {
            analyze_unroll_scalar_loop(
                func,
                functions,
                &u64_ranges,
                t,
                max_rpo,
                &loop_set,
                &rpo_pos,
                &def_rpo,
                &all_preds,
                &block_phis,
                &costs,
                &safe_midpoint_ops,
                &invariants,
            )
        } else {
            None
        };
        let vec_update_plan = if unroll_plan.is_none() && clean_inner {
            analyze_vector_update_loop(
                func,
                t,
                max_rpo,
                &loop_set,
                &rpo_pos,
                &def_rpo,
                &all_preds,
                &block_phis,
                &costs,
                &safe_midpoint_ops,
                &invariants,
                vector_plan.as_ref(),
            )
        } else {
            None
        };
        let push_plan = if unroll_plan.is_none() && vec_update_plan.is_none() && clean_inner && !invariants.is_empty() {
            analyze_binary_push_loop(
                func,
                t,
                max_rpo,
                &loop_set,
                &rpo_pos,
                &def_rpo,
                &all_preds,
                &block_phis,
                &costs,
                &safe_midpoint_ops,
                &invariants,
                vector_plan.as_ref(),
                &u64_ranges,
            )
        } else {
            None
        };
        // Recognize backward Vec<u64> scan loops:
        //   pos = len(vec); while pos > 0 andalso vec[pos - 1] <cmp> key { pos -= 1; }
        let scan_plan = if unroll_plan.is_none() && vec_update_plan.is_none() && push_plan.is_none()
            && clean_inner
            && block_phis[t].len() == 1
            && costs[t] == 1
            && func.kinds[block_phis[t][0].0 .0] == ValueShape::U64
        {
            (|| -> Option<BackwardScanLoop> {
                let (pos_phi, phi_srcs) = &block_phis[t][0];
                if phi_srcs.len() != 2 {
                    return None;
                }
                let (entry_blk, pos_init) = phi_srcs
                    .iter()
                    .copied()
                    .find(|(b, _)| !loop_set.contains(&b.0))?;
                let (latch_blk, pos_next) = phi_srcs
                    .iter()
                    .copied()
                    .find(|(b, _)| loop_set.contains(&b.0))?;
                let h_ops: Vec<&Op> = func.blocks[t]
                    .operations
                    .iter()
                    .filter(|o| !matches!(o, Op::Phi { .. }))
                    .collect();
                if h_ops.len() != 2 {
                    return None;
                }
                let Op::Const { dest: z_reg, value: celc_mir::sum_layout::Value::U64(0) } = h_ops[0] else {
                    return None;
                };
                let Op::Binary { dest: hc_reg, op: celc_mir::nested::Binary::Greater, left: hl, right: hr } = h_ops[1] else {
                    return None;
                };
                if *hl != *pos_phi || *hr != *z_reg {
                    return None;
                }
                let Some(Exit::Branch { condition: hcond, yes: b_body, no: b_exit }) = func.blocks[t].exit else {
                    return None;
                };
                if hcond != *hc_reg || loop_set.contains(&b_exit.0) {
                    return None;
                }
                let bi = b_body.0;
                if all_preds[bi].len() != 1 || costs[bi] != 0 {
                    return None;
                }
                let bops = &func.blocks[bi].operations;
                if bops.len() != 4 {
                    return None;
                }
                let Op::Const { dest: o1, value: celc_mir::sum_layout::Value::U64(1) } = bops[0] else {
                    return None;
                };
                let Op::Binary { dest: idx_r, op: celc_mir::nested::Binary::Subtract, left: sl, right: sr } = bops[1] else {
                    return None;
                };
                if sl != *pos_phi || sr != o1 {
                    return None;
                }
                let Op::Index { dest: val_r, source: vec_reg, index: ir } = bops[2] else {
                    return None;
                };
                if ir != idx_r
                    || def_rpo[vec_reg.0] >= rpo_pos[t]
                    || func.kinds[vec_reg.0] != ValueShape::Vector(Box::new(ValueShape::U64))
                {
                    return None;
                }
                let mut len_ok = false;
                for op in &func.blocks[entry_blk.0].operations {
                    if let Op::Len { dest: ld, source: ls } = op {
                        if *ld == pos_init && *ls == vec_reg {
                            len_ok = true;
                        }
                    } else if len_ok && !matches!(op, Op::Const { .. }) {
                        len_ok = false;
                    }
                }
                if !len_ok {
                    return None;
                }
                let Op::Binary { dest: cmp_r, op: cmp_op, left: cl, right: cr } = bops[3] else {
                    return None;
                };
                let (key_reg, cmp_cc) = if cl == val_r && def_rpo[cr.0] < rpo_pos[t] && func.kinds[cr.0] == ValueShape::U64 {
                    let cc = match cmp_op {
                        celc_mir::nested::Binary::Greater => IntCC::UnsignedGreaterThan,
                        celc_mir::nested::Binary::GreaterEqual => IntCC::UnsignedGreaterThanOrEqual,
                        celc_mir::nested::Binary::Less => IntCC::UnsignedLessThan,
                        celc_mir::nested::Binary::LessEqual => IntCC::UnsignedLessThanOrEqual,
                        _ => return None,
                    };
                    (cr, cc)
                } else if cr == val_r && def_rpo[cl.0] < rpo_pos[t] && func.kinds[cl.0] == ValueShape::U64 {
                    let cc = match cmp_op {
                        celc_mir::nested::Binary::Greater => IntCC::UnsignedLessThan,
                        celc_mir::nested::Binary::GreaterEqual => IntCC::UnsignedLessThanOrEqual,
                        celc_mir::nested::Binary::Less => IntCC::UnsignedGreaterThan,
                        celc_mir::nested::Binary::LessEqual => IntCC::UnsignedGreaterThanOrEqual,
                        _ => return None,
                    };
                    (cl, cc)
                } else {
                    return None;
                };
                let br_blk = match func.blocks[bi].exit {
                    Some(Exit::Jump(nxt))
                        if all_preds[nxt.0].len() == 1
                            && costs[nxt.0] == 0
                            && func.blocks[nxt.0].operations.is_empty() =>
                    {
                        nxt.0
                    }
                    _ => bi,
                };
                let Some(Exit::Branch { condition: bc, yes: by, no: bn }) = func.blocks[br_blk].exit else {
                    return None;
                };
                if bc != cmp_r || by != latch_blk || bn != b_exit {
                    return None;
                }
                let li = latch_blk.0;
                if all_preds[li].len() != 1 || costs[li] != 0 || func.blocks[li].exit != Some(Exit::Jump(MirBlock(t))) {
                    return None;
                }
                let lops = &func.blocks[li].operations;
                if lops.len() != 2 {
                    return None;
                }
                let Op::Const { dest: lo1, value: celc_mir::sum_layout::Value::U64(1) } = lops[0] else {
                    return None;
                };
                let Op::Binary { dest: ld, op: celc_mir::nested::Binary::Subtract, left: ll, right: lr } = lops[1] else {
                    return None;
                };
                if ld != pos_next || ll != *pos_phi || lr != lo1 {
                    return None;
                }
                Some(BackwardScanLoop {
                    vec_reg,
                    key_reg,
                    cmp_cc,
                })
            })()
        } else {
            None
        };
        let unroll_check = if unroll_plan.is_some() || vec_update_plan.is_some() || push_plan.is_some() || scan_plan.is_some() {
            let uc = builder.create_block();
            for (dest, _) in &block_phis[t] {
                let layout = ShapeLayout::of(&func.kinds[dest.0]).unwrap();
                for ty in layout.slots {
                    builder.append_block_param(uc, ty);
                }
            }
            for &inv in &invariants {
                let layout = ShapeLayout::of(&func.kinds[inv.0]).unwrap();
                for ty in layout.slots {
                    builder.append_block_param(uc, ty);
                }
            }
            Some(uc)
        } else {
            None
        };
        if crate::jit_fuel::diag_enabled() {
            eprintln!("[unroll] fn={} h={} clean_inner={} invs={} unrolled={} vupd={} bpush={} scan={}", func.name, t, clean_inner, invariants.len(), unroll_plan.is_some(), vec_update_plan.is_some(), push_plan.is_some(), scan_plan.is_some());
        }
        split_loops.insert(
            t,
            SplitLoopInfo { outer_header, inner_header, unroll_check, unroll_plan, vec_update_plan, push_plan, scan_plan, loop_set, invariants },
        );
    }
    let func_has_outer_containers = func.kinds.iter().any(|s| {
        matches!(s, ValueShape::Vector(_) | ValueShape::Map(_))
            || matches!(s, ValueShape::Struct { name, .. } if name.starts_with("__cel_owned_") || name.starts_with("__cel_heap_"))
    });
    let func_allocates_bin_or_text = func.blocks.iter().any(|b| {
        b.operations.iter().any(|op| match op {
            Op::BinaryNew { .. }
            | Op::BinaryPush { .. }
            | Op::BinaryConcat { .. }
            | Op::TextSplice { .. }
            | Op::TextTruncate { .. } => true,
            Op::TextConcat { dest, .. } => !ephemeral_concat_map_keys.contains_key(dest),
            Op::Slice { source, .. } => matches!(
                func.kinds[source.0],
                ValueShape::Binary | ValueShape::Text | ValueShape::HeapText
            ),
            Op::Call { dest, name, .. } => {
                if ephemeral_pack_u64.contains_key(&dest.0)
                    || ephemeral_blobs.contains_key(&dest.0)
                    || matches!(
                        super::codecs::operation(name),
                        Some(super::codecs::Codec::Value(
                            celc_parser::value_builtins::ValueBuiltin::BinaryUnpackU64
                        ))
                    )
                {
                    false
                } else if let Some(dop) = super::host_call::direct_table_op(name) {
                    use super::host_call::DirectTableOp;
                    match dop {
                        DirectTableOp::PdictGet | DirectTableOp::PtermGet => {
                            !fused_get_map.contains_key(&dest.0)
                        }
                        DirectTableOp::PdictPut
                        | DirectTableOp::PdictErase
                        | DirectTableOp::PtermPut
                        | DirectTableOp::PtermErase => {
                            !(matches!(func.kinds[dest.0], ValueShape::Result(..)) && dead_ok_results[dest.0])
                        }
                        _ => true,
                    }
                } else {
                    super::host_call::recognizes(name) || super::codecs::operation(name).is_some()
                }
            }
            Op::CallUnit { name, .. } => {
                if matches!(
                    super::host_call::direct_table_op(name),
                    Some(
                        super::host_call::DirectTableOp::PdictPut
                            | super::host_call::DirectTableOp::PdictErase
                            | super::host_call::DirectTableOp::PtermPut
                            | super::host_call::DirectTableOp::PtermErase
                    )
                ) {
                    false
                } else {
                    super::host_call::recognizes(name) || super::codecs::operation(name).is_some()
                }
            }
            _ => false,
        })
    });
    let _ = (func_has_outer_containers, func_allocates_bin_or_text);
    let lens_in_place_ops = compute_in_block_lens_indices(func, vector_plan.as_ref(), &elided_clones);
    let scratch_vec_blocks: Vec<usize> = local_scratch_vec
        .iter()
        .map(|sv| sv.0)
        .chain(extra_cached_vecs.iter().map(|sv| sv.0))
        .collect();
    let mut loop_arena_headers: HashMap<usize, (usize, cranelift_codegen::ir::StackSlot)> = HashMap::new();
    let mut loop_arena_preheaders: HashMap<usize, Vec<cranelift_codegen::ir::StackSlot>> = HashMap::new();
    {
        let mut fwd_preds: Vec<Vec<usize>> = vec![Vec::new(); func.blocks.len()];
        let mut has_back_edge: Vec<bool> = vec![false; func.blocks.len()];
        for (bi, blk) in func.blocks.iter().enumerate() {
            if rpo_pos[bi] == usize::MAX { continue; }
            let mut record_edge = |tgt: usize| {
                if rpo_pos[tgt] == usize::MAX { return; }
                if rpo_pos[bi] >= rpo_pos[tgt] {
                    has_back_edge[tgt] = true;
                } else {
                    fwd_preds[tgt].push(bi);
                }
            };
            match &blk.exit {
                Some(Exit::Jump(t)) => record_edge(t.0),
                Some(Exit::Branch { yes, no, .. }) => { record_edge(yes.0); record_edge(no.0); }
                _ => {}
            }
        }
        for h in 0..func.blocks.len() {
            if has_fault_targets || !has_back_edge[h] || fwd_preds[h].len() != 1 {
                continue;
            }
            let pre = fwd_preds[h][0];
            if !matches!(func.blocks[pre].exit, Some(Exit::Jump(t)) if t.0 == h) {
                continue;
            }
            if !loop_qualifies_for_arena8_rewind(
                func,
                h,
                &rpo_pos,
                &all_preds,
                &block_phis,
                vector_plan.as_ref(),
                functions,
                &scratch_vec_blocks,
            ) {
                continue;
            }
            let ss = builder.create_sized_stack_slot(StackSlotData::new(
                StackSlotKind::ExplicitSlot,
                std::mem::size_of::<super::binary::LoopArenaMark8>() as u32,
                3,
            ));
            loop_arena_headers.insert(h, (pre, ss));
            loop_arena_preheaders.entry(pre).or_default().push(ss);
        }
    }
    let mut saved_inv_regs: Option<(std::collections::HashSet<usize>, Vec<(Reg, Vec<ClifVal>, Vec<ClifVal>)>)> = None;
    for b_idx in rpo {
        if let Some((ref lset, ref saved)) = saved_inv_regs {
            if lset.contains(&b_idx) {
                for (r, _, promoted) in saved {
                    regs[r.0] = promoted.clone();
                }
            } else {
                for (r, orig, _) in saved {
                    regs[r.0] = orig.clone();
                }
            }
        }
        if selected[b_idx] { continue; }
        let mir_block = &func.blocks[b_idx];
        let cb = mir_blocks[b_idx];
        let body_block = if let Some(info) = split_loops.get(&b_idx) {
            let outer_header = info.outer_header;
            let inner_header = info.inner_header;
            // Entry edge (mir_blocks[b_idx]) enters unroll_check (if unrolled) or deducts fuel and enters outer_header.
            builder.switch_to_block(cb);
            let mut entry_params: Vec<ClifVal> = builder.block_params(cb).to_vec();
            for &inv in &info.invariants {
                entry_params.extend_from_slice(&regs[inv.0]);
            }
            if let (Some(uc), Some(plan)) = (info.unroll_check, info.unroll_plan.as_ref()) {
                let mut preloaded_slice_views: HashMap<Reg, (ClifVal, ClifVal)> = HashMap::new();
                for &(src_reg, is_vec) in &plan.indexed_sources {
                    if is_vec && !entry_vec_hdrs.contains_key(&src_reg) {
                        if let ValueShape::Slice(elem) = &func.kinds[src_reg.0] {
                            let view = super::ops::load_slice_view_guarded(
                                &mut builder,
                                ctx_ptr,
                                elem,
                                regs[src_reg.0][0],
                                regs[src_reg.0][1],
                            )?;
                            preloaded_slice_views.insert(src_reg, view);
                        }
                    }
                }
                builder.ins().jump(uc, &entry_params);

                let unroll_body = builder.create_block();
                let tail_entry = builder.create_block();
                let param_tys: Vec<cranelift_codegen::ir::Type> = builder
                    .block_params(uc)
                    .iter()
                    .map(|&v| builder.func.dfg.value_type(v))
                    .collect();
                for &ty in &param_tys {
                    builder.append_block_param(unroll_body, ty);
                    builder.append_block_param(tail_entry, ty);
                }
                let n_phis = block_phis[b_idx].len();
                let lim_inv_idx = match plan.limit {
                    UnrollLimit::InvariantReg(lim_r) => {
                        Some(info.invariants.iter().position(|&r| r == lim_r).unwrap())
                    }
                    UnrollLimit::SeqLen { .. } => None,
                };

                // unroll_check: load indexed sequence headers first so SeqLen limits are immediately available!
                builder.switch_to_block(uc);
                let uc_params: Vec<ClifVal> = builder.block_params(uc).to_vec();
                let mut indexed_ptrs: HashMap<Reg, ClifVal> = HashMap::new();
                let mut indexed_lens: HashMap<Reg, ClifVal> = HashMap::new();
                if !plan.indexed_sources.is_empty() {
                    let pty = builder.func.dfg.value_type(ctx_ptr);
                    for &(src_reg, is_vec) in &plan.indexed_sources {
                        let (dp, sl) = if is_vec {
                            if let Some(&pair) = entry_vec_hdrs.get(&src_reg) {
                                pair
                            } else if let Some(&pair) = preloaded_slice_views.get(&src_reg) {
                                pair
                            } else if let Some((_, _, _, _, _, sv_ptr, sv_len, _, _)) = local_scratch_vec
                                .iter()
                                .chain(extra_cached_vecs.iter())
                                .find(|sv| sv.8.contains(&src_reg))
                            {
                                (builder.use_var(*sv_ptr), builder.use_var(*sv_len))
                            } else {
                                let hdrs = builder.ins().load(pty, MemFlags::trusted(), ctx_ptr, super::OFF_VEC_HEADERS_PTR);
                                let vh = regs[src_reg.0][0];
                                let hoff = builder.ins().ishl_imm(vh, 4);
                                let hdr = builder.ins().iadd(hdrs, hoff);
                                let dp = builder.ins().load(pty, MemFlags::trusted(), hdr, 0);
                                let sl = builder.ins().uload32(MemFlags::trusted(), hdr, 8);
                                (dp, sl)
                            }
                        } else if let Some(&pair) = entry_bin_hdrs.get(&src_reg) {
                            pair
                        } else {
                            let hdrs = builder.ins().load(pty, MemFlags::trusted(), ctx_ptr, super::OFF_BINARY_HEADERS_PTR);
                            let bh = regs[src_reg.0][0];
                            let hoff = builder.ins().ishl_imm(bh, 4);
                            let hdr = builder.ins().iadd(hdrs, hoff);
                            let dp = builder.ins().load(pty, MemFlags::trusted(), hdr, 0);
                            let sl = builder.ins().load(types::I64, MemFlags::trusted(), hdr, 8);
                            (dp, sl)
                        };
                        indexed_ptrs.insert(src_reg, dp);
                        indexed_lens.insert(src_reg, sl);
                    }
                }
                let uc_iv = uc_params[plan.iv_phi_idx];
                let uc_lim = match plan.limit {
                    UnrollLimit::InvariantReg(_) => uc_params[n_phis + lim_inv_idx.unwrap()],
                    UnrollLimit::SeqLen { seq, .. } => indexed_lens[&seq],
                };
                let cond_lt = builder.ins().icmp(IntCC::UnsignedLessThan, uc_iv, uc_lim);
                let rem = builder.ins().isub(uc_lim, uc_iv);
                let enough_rem = builder.ins().icmp_imm(IntCC::UnsignedGreaterThanOrEqual, rem, 4);
                let cur_fuel = helpers.safepoint.counter.get(&mut builder);
                let base_batch_cost = 4 * plan.iter_cost;
                let max_batch_cost = 4 * plan.max_iter_cost;
                let enough_fuel = builder.ins().icmp_imm(IntCC::SignedGreaterThanOrEqual, cur_fuel, max_batch_cost as i64);
                let ok1 = builder.ins().band(cond_lt, enough_rem);
                let mut ok = builder.ins().band(ok1, enough_fuel);
                for &g_reg in &plan.small_u64_guards {
                    let g_val = if let Some(ii) = info.invariants.iter().position(|&r| r == g_reg) {
                        uc_params[n_phis + ii]
                    } else {
                        regs[g_reg.0][0]
                    };
                    let g_ok = builder.ins().icmp_imm(IntCC::UnsignedLessThan, g_val, 1i64 << 24);
                    ok = builder.ins().band(ok, g_ok);
                }
                if !plan.indexed_sources.is_empty() {
                    let lim_safe = builder.ins().icmp_imm(IntCC::UnsignedLessThan, uc_lim, 1i64 << 50);
                    ok = builder.ins().band(ok, lim_safe);
                    let lim_m1 = builder.ins().iadd_imm(uc_lim, -1);
                    let get_uc_u64 = |r: Reg| -> ClifVal {
                        if let Some(ii) = info.invariants.iter().position(|&inv| inv == r) {
                            uc_params[n_phis + ii]
                        } else {
                            regs[r.0][0]
                        }
                    };
                    for &(src_reg, af) in &plan.indexed_checks {
                        if matches!(plan.limit, UnrollLimit::SeqLen { seq, .. } if seq == src_reg)
                            && af.stride == PreheaderU64::Const(1)
                            && af.base == PreheaderU64::Const(0)
                        {
                            continue;
                        }
                        let sl = indexed_lens[&src_reg];
                        let scaled = match af.stride {
                            PreheaderU64::Const(1) => lim_m1,
                            PreheaderU64::Const(a) => builder.ins().imul_imm(lim_m1, a as i64),
                            PreheaderU64::Inv(r) => {
                                let sv = get_uc_u64(r);
                                builder.ins().imul(lim_m1, sv)
                            }
                            PreheaderU64::InvMul(r1, r2) => {
                                let p = builder.ins().imul(get_uc_u64(r1), get_uc_u64(r2));
                                builder.ins().imul(lim_m1, p)
                            }
                        };
                        let max_idx = match af.base {
                            PreheaderU64::Const(0) => scaled,
                            PreheaderU64::Const(b) => builder.ins().iadd_imm(scaled, b as i64),
                            PreheaderU64::Inv(r) => builder.ins().iadd(scaled, get_uc_u64(r)),
                            PreheaderU64::InvMul(r1, r2) => {
                                let bv = builder.ins().imul(get_uc_u64(r1), get_uc_u64(r2));
                                builder.ins().iadd(scaled, bv)
                            }
                        };
                        let ib = builder.ins().icmp(IntCC::UnsignedLessThan, max_idx, sl);
                        ok = builder.ins().band(ok, ib);
                    }
                }
                if plan.inline_leaves.is_empty() {
                    builder.ins().brif(ok, unroll_body, &uc_params, tail_entry, &uc_params);
                } else {
                    let unroll_pre = builder.create_block();
                    builder.ins().brif(ok, unroll_pre, &[], tail_entry, &uc_params);
                    builder.switch_to_block(unroll_pre);
                    let mut prev_leaf_bytes: Option<usize> = None;
                    for lname in &plan.inline_leaves {
                        let leaf = functions[lname.as_str()];
                        admit_inline_frame(&mut builder, ctx_ptr, next_rem, fault_block, leaf, prev_leaf_bytes, None);
                        let b = super::logical_frame_bytes(leaf);
                        prev_leaf_bytes = Some(b.max(prev_leaf_bytes.unwrap_or(0)));
                    }
                    builder.ins().jump(unroll_body, &uc_params);
                }

                // unroll_body: run 4 speculative SSA iterations; if any overflow flag triggers,
                // roll back cleanly to 1x `tail_entry(&ub_params)` BEFORE deducting fuel!
                builder.switch_to_block(unroll_body);
                let ub_params: Vec<ClifVal> = builder.block_params(unroll_body).to_vec();
                let mut vals: HashMap<Reg, ClifVal> = HashMap::new();
                let mut struct_vals: HashMap<Reg, Vec<ClifVal>> = HashMap::new();
                let mut consts: HashMap<Reg, u64> = HashMap::new();
                let mut batch_ovf: Option<ClifVal> = None;
                let mut dyn_extra_fuel: Option<ClifVal> = None;
                for (pi, (dest, _)) in block_phis[b_idx].iter().enumerate() {
                    vals.insert(*dest, ub_params[pi]);
                }
                for (ii, &inv) in info.invariants.iter().enumerate() {
                    vals.insert(inv, ub_params[n_phis + ii]);
                    if let Some(c) = const_ints[inv.0] {
                        consts.insert(inv, c);
                    }
                }
                let mut precomp_affine: HashMap<(usize, Reg), ClifVal> = HashMap::new();
                for rec in &plan.affine_recs {
                    let p0 = vals[&rec.phi_reg];
                    let mut cur_a = 1u64;
                    let mut cur_c = 0u64;
                    for k in 0..4usize {
                        cur_a = cur_a.wrapping_mul(rec.a) & rec.mask;
                        cur_c = cur_c.wrapping_mul(rec.a).wrapping_add(rec.c) & rec.mask;
                        let prod = builder.ins().imul_imm(p0, cur_a as i64);
                        let sum = builder.ins().iadd_imm(prod, cur_c as i64);
                        let masked = builder.ins().band_imm(sum, rec.mask as i64);
                        precomp_affine.insert((k, rec.dest_reg), masked);
                    }
                }
                let mut tree_terms: Vec<[Option<ClifVal>; 4]> = vec![[None; 4]; plan.tree_reductions.len()];
                #[allow(clippy::needless_range_loop)]
                for iter_idx in 0..4usize {
                    for step in &plan.steps {
                        match step {
                            ScalarBodyStep::IndexRead { dest, source, kind, index } => {
                                let dp = indexed_ptrs[source];
                                let iv_v = vals[index];
                                match *kind {
                                    UnrollIndexKind::VecU64 => {
                                        let off = builder.ins().ishl_imm(iv_v, 3);
                                        let addr = builder.ins().iadd(dp, off);
                                        let v = builder.ins().load(types::I64, MemFlags::trusted(), addr, 0);
                                        vals.insert(*dest, v);
                                    }
                                    UnrollIndexKind::VecF64 => {
                                        let off = builder.ins().ishl_imm(iv_v, 3);
                                        let addr = builder.ins().iadd(dp, off);
                                        let v = builder.ins().load(types::F64, MemFlags::trusted(), addr, 0);
                                        vals.insert(*dest, v);
                                    }
                                    UnrollIndexKind::BinaryByte => {
                                        let addr = builder.ins().iadd(dp, iv_v);
                                        let v = builder.ins().uload8(types::I64, MemFlags::trusted(), addr, 0);
                                        vals.insert(*dest, v);
                                    }
                                    UnrollIndexKind::VecFlatU64Struct(arity) => {
                                        let byte_stride = (arity as i64) * 8;
                                        let off = if (byte_stride as u64).is_power_of_two() {
                                            builder.ins().ishl_imm(iv_v, (byte_stride as u64).trailing_zeros() as i64)
                                        } else {
                                            builder.ins().imul_imm(iv_v, byte_stride)
                                        };
                                        let addr = builder.ins().iadd(dp, off);
                                        let mut sv = Vec::with_capacity(arity as usize);
                                        for fi in 0..(arity as usize) {
                                            sv.push(builder.ins().load(types::I64, MemFlags::trusted(), addr, (fi as i32) * 8));
                                        }
                                        struct_vals.insert(*dest, sv);
                                    }
                                }
                            }
                            ScalarBodyStep::InlineScalarCall { dest, callee_name, args, leaf_proven_safe } => {
                                let leaf = functions[callee_name.as_str()];
                                let mut lvals: HashMap<Reg, ClifVal> = HashMap::new();
                                let mut lstructs: HashMap<Reg, Vec<ClifVal>> = HashMap::new();
                                let mut lconsts: HashMap<Reg, u64> = HashMap::new();
                                for (param, arg) in leaf.parameters.iter().zip(args.iter()) {
                                    if let Some(sv) = struct_vals.get(arg).cloned() {
                                        lstructs.insert(*param, sv);
                                    } else {
                                        lvals.insert(*param, vals[arg]);
                                        if let Some(&c) = consts.get(arg) {
                                            lconsts.insert(*param, c);
                                        }
                                    }
                                }
                                let empty_ranges = super::branches::U64RangeInfo { regs: Vec::new(), record_fields: HashMap::new() };
                                for lop in &leaf.blocks[0].operations {
                                    emit_unroll_scalar_op_ext(
                                        &mut builder,
                                        leaf,
                                        lop,
                                        &mut lvals,
                                        &mut lstructs,
                                        &mut lconsts,
                                        &empty_ranges,
                                        leaf_proven_safe,
                                        None,
                                        &mut batch_ovf,
                                    );
                                }
                                let Some(Exit::Return(ret)) = leaf.blocks[0].exit else {
                                    unreachable!();
                                };
                                vals.insert(*dest, lvals[&ret]);
                            }
                            ScalarBodyStep::Op(bi, oi) => {
                                let op = &func.blocks[*bi].operations[*oi];
                                if let Some(d) = celc_mir::nested::defined_register_iter(op).next() {
                                    if let Some(&pv) = precomp_affine.get(&(iter_idx, d)) {
                                        vals.insert(d, pv);
                                        continue;
                                    }
                                    if let Some(tri) = plan.tree_reductions.iter().position(|tr| tr.add_dest == d) {
                                        tree_terms[tri][iter_idx] = Some(vals[&plan.tree_reductions[tri].term_reg]);
                                        continue;
                                    }
                                }
                                emit_unroll_scalar_op_ext(
                                    &mut builder,
                                    func,
                                    op,
                                    &mut vals,
                                    &mut struct_vals,
                                    &mut consts,
                                    &u64_ranges,
                                    &plan.proven_no_ovf,
                                    None,
                                    &mut batch_ovf,
                                );
                            }
                            ScalarBodyStep::Select2 { pre_ops, pre_cost, cond, cond2, yes_ops, no_ops, join_phis, extra_yes_cost, extra_no_cost } => {
                                let pre_mask = match cond2 {
                                    Some((_, false)) => builder.ins().bxor_imm(vals[cond], 1),
                                    _ => vals[cond],
                                };
                                if *pre_cost > 0 {
                                    let pc_yes = builder.ins().iconst(types::I64, *pre_cost);
                                    let pc_no = builder.ins().iconst(types::I64, 0);
                                    let pc = builder.ins().select(pre_mask, pc_yes, pc_no);
                                    dyn_extra_fuel = Some(match dyn_extra_fuel {
                                        Some(prev) => builder.ins().iadd(prev, pc),
                                        None => pc,
                                    });
                                }
                                for &(bi, oi) in pre_ops {
                                    emit_unroll_scalar_op_ext(
                                        &mut builder,
                                        func,
                                        &func.blocks[bi].operations[oi],
                                        &mut vals,
                                        &mut struct_vals,
                                        &mut consts,
                                        &u64_ranges,
                                        &plan.proven_no_ovf,
                                        Some(pre_mask),
                                        &mut batch_ovf,
                                    );
                                }
                                let cv = match cond2 {
                                    None => vals[cond],
                                    Some((c2, true)) => builder.ins().band(vals[cond], vals[c2]),
                                    Some((c2, false)) => builder.ins().bor(vals[cond], vals[c2]),
                                };
                                for &(bi, oi) in yes_ops {
                                    emit_unroll_scalar_op_ext(
                                        &mut builder,
                                        func,
                                        &func.blocks[bi].operations[oi],
                                        &mut vals,
                                        &mut struct_vals,
                                        &mut consts,
                                        &u64_ranges,
                                        &plan.proven_no_ovf,
                                        Some(cv),
                                        &mut batch_ovf,
                                    );
                                }
                                let not_cv = (!no_ops.is_empty()).then(|| builder.ins().bxor_imm(cv, 1));
                                for &(bi, oi) in no_ops {
                                    emit_unroll_scalar_op_ext(
                                        &mut builder,
                                        func,
                                        &func.blocks[bi].operations[oi],
                                        &mut vals,
                                        &mut struct_vals,
                                        &mut consts,
                                        &u64_ranges,
                                        &plan.proven_no_ovf,
                                        not_cv,
                                        &mut batch_ovf,
                                    );
                                }
                                if *extra_yes_cost != *extra_no_cost {
                                    let ey = builder.ins().iconst(types::I64, *extra_yes_cost);
                                    let en = builder.ins().iconst(types::I64, *extra_no_cost);
                                    let ec = builder.ins().select(cv, ey, en);
                                    dyn_extra_fuel = Some(match dyn_extra_fuel {
                                        Some(prev) => builder.ins().iadd(prev, ec),
                                        None => ec,
                                    });
                                }
                                for &(pd, yr, nr) in join_phis {
                                    let sel = if func.kinds[pd.0] == ValueShape::U64
                                        && consts.get(&yr) == Some(&1)
                                        && consts.get(&nr) == Some(&0)
                                    {
                                        builder.ins().uextend(types::I64, cv)
                                    } else if func.kinds[pd.0] == ValueShape::U64
                                        && consts.get(&yr) == Some(&0)
                                        && consts.get(&nr) == Some(&1)
                                    {
                                        let inv = builder.ins().bxor_imm(cv, 1);
                                        builder.ins().uextend(types::I64, inv)
                                    } else {
                                        builder.ins().select(cv, vals[&yr], vals[&nr])
                                    };
                                    vals.insert(pd, sel);
                                }
                            }
                        }
                    }
                    let mut next_phis: Vec<(Reg, ClifVal)> = Vec::with_capacity(n_phis);
                    for (pi, (dest, _)) in block_phis[b_idx].iter().enumerate() {
                        if plan.tree_reductions.iter().any(|tr| tr.phi_idx == pi) {
                            continue;
                        }
                        next_phis.push((*dest, vals[&plan.latch_phi_sources[pi]]));
                    }
                    for (dest, nv) in next_phis {
                        vals.insert(dest, nv);
                    }
                }
                for (tri, tr) in plan.tree_reductions.iter().enumerate() {
                    let [Some(t0), Some(t1), Some(t2), Some(t3)] = tree_terms[tri] else {
                        unreachable!()
                    };
                    let acc0 = ub_params[tr.phi_idx];
                    let acc4 = if tr.proven_safe {
                        let s01 = builder.ins().iadd(t0, t1);
                        let s23 = builder.ins().iadd(t2, t3);
                        let s0123 = builder.ins().iadd(s01, s23);
                        builder.ins().iadd(acc0, s0123)
                    } else {
                        let (s01, o01) = builder.ins().uadd_overflow(t0, t1);
                        let (s23, o23) = builder.ins().uadd_overflow(t2, t3);
                        let (s0123, o0123) = builder.ins().uadd_overflow(s01, s23);
                        let (res, oacc) = builder.ins().uadd_overflow(acc0, s0123);
                        let oa = builder.ins().bor(o01, o23);
                        let ob = builder.ins().bor(o0123, oacc);
                        let oall = builder.ins().bor(oa, ob);
                        batch_ovf = Some(match batch_ovf {
                            Some(prev) => builder.ins().bor(prev, oall),
                            None => oall,
                        });
                        res
                    };
                    vals.insert(tr.phi_reg, acc4);
                }
                if let Some(ovf) = batch_ovf {
                    let commit_blk = builder.create_block();
                    let bail_blk = builder.create_block();
                    builder.set_cold_block(bail_blk);
                    builder.ins().brif(ovf, bail_blk, &[], commit_blk, &[]);
                    builder.switch_to_block(bail_blk);
                    builder.ins().jump(tail_entry, &ub_params);
                    builder.switch_to_block(commit_blk);
                }
                let mut new_fuel = helpers.safepoint.counter.subtract(&mut builder, base_batch_cost);
                if let Some(ef) = dyn_extra_fuel {
                    helpers.safepoint.counter.subtract_val(&mut builder, ef);
                    new_fuel = helpers.safepoint.counter.get(&mut builder);
                }
                let mut next_params: Vec<ClifVal> = Vec::with_capacity(ub_params.len());
                for (dest, _) in &block_phis[b_idx] {
                    next_params.push(vals[dest]);
                }
                next_params.extend_from_slice(&ub_params[n_phis..]);
                let ub_iv_next = next_params[plan.iv_phi_idx];
                let ub_lim = match plan.limit {
                    UnrollLimit::InvariantReg(_) => ub_params[n_phis + lim_inv_idx.unwrap()],
                    UnrollLimit::SeqLen { seq, .. } => indexed_lens[&seq],
                };
                let rem_next = builder.ins().isub(ub_lim, ub_iv_next);
                let enough_rem_next = builder.ins().icmp_imm(IntCC::UnsignedGreaterThanOrEqual, rem_next, 4);
                let enough_fuel_next = builder.ins().icmp_imm(IntCC::SignedGreaterThanOrEqual, new_fuel, max_batch_cost as i64);
                let keep_going = builder.ins().band(enough_rem_next, enough_fuel_next);
                builder.ins().brif(keep_going, unroll_body, &next_params, tail_entry, &next_params);

                // tail_entry: deduct 1x header cost and enter exact 1x outer_header
                builder.switch_to_block(tail_entry);
                let tail_params: Vec<ClifVal> = builder.block_params(tail_entry).to_vec();
                let _ = helpers.safepoint.counter.subtract(&mut builder, costs[b_idx]);
                builder.ins().jump(outer_header, &tail_params);
            } else if let (Some(uc), Some(vplan)) = (info.unroll_check, info.vec_update_plan.as_ref()) {
                builder.ins().jump(uc, &entry_params);

                let vu_body = builder.create_block();
                let tail_entry = builder.create_block();
                let pty = builder.func.dfg.value_type(ctx_ptr);
                let param_tys: Vec<cranelift_codegen::ir::Type> = builder
                    .block_params(uc)
                    .iter()
                    .map(|&v| builder.func.dfg.value_type(v))
                    .collect();
                for &ty in &param_tys {
                    builder.append_block_param(vu_body, ty);
                    builder.append_block_param(tail_entry, ty);
                }
                let n_phis = block_phis[b_idx].len();
                let lim_inv_idx = match vplan.limit {
                    VecUpdateLimit::InvariantReg(lim_r) => {
                        Some(info.invariants.iter().position(|&r| r == lim_r).unwrap())
                    }
                    VecUpdateLimit::PhiVecLen => None,
                };

                builder.switch_to_block(uc);
                let uc_params: Vec<ClifVal> = builder.block_params(uc).to_vec();
                let vh0 = uc_params[vplan.vec_phi_idx];
                let hdrs0 = builder.ins().load(pty, MemFlags::trusted(), ctx_ptr, super::OFF_VEC_HEADERS_PTR);
                let hoff0 = builder.ins().ishl_imm(vh0, 4);
                let hdr0 = builder.ins().iadd(hdrs0, hoff0);
                let dp0 = builder.ins().load(pty, MemFlags::trusted(), hdr0, 0);
                let vlen0 = builder.ins().uload32(MemFlags::trusted(), hdr0, 8);
                let fcap0 = builder.ins().uload32(MemFlags::trusted(), hdr0, 12);
                let uc_iv = uc_params[vplan.iv_phi_idx];
                let uc_lim = match vplan.limit {
                    VecUpdateLimit::InvariantReg(_) => uc_params[n_phis + lim_inv_idx.unwrap()],
                    VecUpdateLimit::PhiVecLen => vlen0,
                };
                let has_fcap = builder.ins().icmp_imm(IntCC::NotEqual, fcap0, 0);
                let lim_in_bounds = builder.ins().icmp(IntCC::UnsignedLessThanOrEqual, uc_lim, vlen0);
                let cond_lt = builder.ins().icmp(IntCC::UnsignedLessThan, uc_iv, uc_lim);
                let rem = builder.ins().isub(uc_lim, uc_iv);
                let enough_rem = builder.ins().icmp_imm(IntCC::UnsignedGreaterThanOrEqual, rem, 4);
                let cur_fuel = helpers.safepoint.counter.get(&mut builder);
                let batch_cost = 4 * vplan.iter_cost;
                let enough_fuel = builder.ins().icmp_imm(IntCC::SignedGreaterThanOrEqual, cur_fuel, batch_cost as i64);
                let ok1 = builder.ins().band(has_fcap, lim_in_bounds);
                let ok2 = builder.ins().band(cond_lt, enough_rem);
                let ok3 = builder.ins().band(ok1, ok2);
                let ok = builder.ins().band(ok3, enough_fuel);
                builder.ins().brif(ok, vu_body, &uc_params, tail_entry, &uc_params);

                builder.switch_to_block(vu_body);
                let ub_params: Vec<ClifVal> = builder.block_params(vu_body).to_vec();
                let cur_vh = ub_params[vplan.vec_phi_idx];
                let mut vals: HashMap<Reg, ClifVal> = HashMap::new();
                let mut struct_vals: HashMap<Reg, Vec<ClifVal>> = HashMap::new();
                let mut consts: HashMap<Reg, u64> = HashMap::new();
                let mut batch_ovf: Option<ClifVal> = None;
                for (pi, (dest, _)) in block_phis[b_idx].iter().enumerate() {
                    vals.insert(*dest, ub_params[pi]);
                }
                for (ii, &inv) in info.invariants.iter().enumerate() {
                    vals.insert(inv, ub_params[n_phis + ii]);
                    if let Some(c) = const_ints[inv.0] {
                        consts.insert(inv, c);
                    }
                }
                let arity = match vplan.elem_kind {
                    VecUpdateElemKind::U64 | VecUpdateElemKind::F64 => 1usize,
                    VecUpdateElemKind::FlatU64Struct(a) => a as usize,
                };
                let byte_stride = (arity as i64) * 8;
                let dummy_zero = builder.ins().iconst(types::I64, 0);
                let mut pending_stores: Vec<(ClifVal, Vec<ClifVal>)> = Vec::with_capacity(4);
                for _iter_idx in 0..4usize {
                    let iv_v = vals[&block_phis[b_idx][vplan.iv_phi_idx].0];
                    let elem_off = if (byte_stride as u64).is_power_of_two() {
                        builder.ins().ishl_imm(iv_v, (byte_stride as u64).trailing_zeros() as i64)
                    } else {
                        builder.ins().imul_imm(iv_v, byte_stride)
                    };
                    let elem_addr = builder.ins().iadd(dp0, elem_off);
                    if let Some(read_r) = vplan.read_elem_reg {
                        match vplan.elem_kind {
                            VecUpdateElemKind::U64 => {
                                let v = builder.ins().load(types::I64, MemFlags::trusted(), elem_addr, 0);
                                vals.insert(read_r, v);
                            }
                            VecUpdateElemKind::F64 => {
                                let v = builder.ins().load(types::F64, MemFlags::trusted(), elem_addr, 0);
                                vals.insert(read_r, v);
                            }
                            VecUpdateElemKind::FlatU64Struct(_) => {
                                let mut sv = Vec::with_capacity(arity);
                                for fi in 0..arity {
                                    if (vplan.load_slot_mask & (1u8 << (fi as u8))) != 0 {
                                        sv.push(builder.ins().load(types::I64, MemFlags::trusted(), elem_addr, (fi as i32) * 8));
                                    } else {
                                        sv.push(dummy_zero);
                                    }
                                }
                                struct_vals.insert(read_r, sv);
                            }
                        }
                    }
                    for &(bi, oi) in &vplan.steps {
                        emit_unroll_scalar_op_ext(
                            &mut builder,
                            func,
                            &func.blocks[bi].operations[oi],
                            &mut vals,
                            &mut struct_vals,
                            &mut consts,
                            &u64_ranges,
                            &vplan.proven_no_ovf,
                            None,
                            &mut batch_ovf,
                        );
                    }
                    let write_words = match vplan.elem_kind {
                        VecUpdateElemKind::U64 | VecUpdateElemKind::F64 => vec![vals[&vplan.write_val_reg]],
                        VecUpdateElemKind::FlatU64Struct(_) => struct_vals[&vplan.write_val_reg].clone(),
                    };
                    pending_stores.push((elem_addr, write_words));
                    let next_phis: Vec<ClifVal> = vplan
                        .latch_phi_sources
                        .iter()
                        .enumerate()
                        .map(|(pi, r)| if pi == vplan.vec_phi_idx { cur_vh } else { vals[r] })
                        .collect();
                    for ((dest, _), nv) in block_phis[b_idx].iter().zip(next_phis) {
                        vals.insert(*dest, nv);
                    }
                }
                if let Some(ovf) = batch_ovf {
                    let commit_blk = builder.create_block();
                    let bail_blk = builder.create_block();
                    builder.set_cold_block(bail_blk);
                    builder.ins().brif(ovf, bail_blk, &[], commit_blk, &[]);
                    builder.switch_to_block(bail_blk);
                    builder.ins().jump(tail_entry, &ub_params);
                    builder.switch_to_block(commit_blk);
                }
                let new_fuel = helpers.safepoint.counter.subtract(&mut builder, batch_cost);
                for (elem_addr, words) in pending_stores {
                    for (fi, w) in words.into_iter().enumerate() {
                        if (vplan.store_slot_mask & (1u8 << (fi as u8))) != 0 {
                            builder.ins().store(MemFlags::trusted(), w, elem_addr, (fi as i32) * 8);
                        }
                    }
                }
                let mut next_params: Vec<ClifVal> = Vec::with_capacity(ub_params.len());
                for (pi, (dest, _)) in block_phis[b_idx].iter().enumerate() {
                    if pi == vplan.vec_phi_idx {
                        next_params.push(cur_vh);
                    } else {
                        next_params.push(vals[dest]);
                    }
                }
                next_params.extend_from_slice(&ub_params[n_phis..]);
                let ub_iv_next = next_params[vplan.iv_phi_idx];
                let rem_next = builder.ins().isub(uc_lim, ub_iv_next);
                let enough_rem_next = builder.ins().icmp_imm(IntCC::UnsignedGreaterThanOrEqual, rem_next, 4);
                let enough_fuel_next = builder.ins().icmp_imm(IntCC::SignedGreaterThanOrEqual, new_fuel, batch_cost as i64);
                let keep_going = builder.ins().band(enough_rem_next, enough_fuel_next);
                builder.ins().brif(keep_going, vu_body, &next_params, tail_entry, &next_params);

                builder.switch_to_block(tail_entry);
                let tail_params: Vec<ClifVal> = builder.block_params(tail_entry).to_vec();
                let _ = helpers.safepoint.counter.subtract(&mut builder, costs[b_idx]);
                builder.ins().jump(outer_header, &tail_params);
            } else if let (Some(uc), Some(bplan)) = (info.unroll_check, info.push_plan.as_ref()) {
                builder.ins().jump(uc, &entry_params);

                let bp_enter = builder.create_block();
                let bp_body = builder.create_block();
                let bp_fast = builder.create_block();
                let bp_slow = builder.create_block();
                builder.set_cold_block(bp_slow);
                let bp_next = builder.create_block();
                let bp_exit = builder.create_block();
                let tail_entry = builder.create_block();

                let pty = builder.func.dfg.value_type(ctx_ptr);
                let param_tys: Vec<cranelift_codegen::ir::Type> = builder
                    .block_params(uc)
                    .iter()
                    .map(|&v| builder.func.dfg.value_type(v))
                    .collect();
                for &ty in &param_tys {
                    builder.append_block_param(bp_body, ty);
                    builder.append_block_param(tail_entry, ty);
                }
                // Extra 3 params on bp_body: (data_ptr, cur_len, cap)
                builder.append_block_param(bp_body, pty);
                builder.append_block_param(bp_body, types::I64);
                builder.append_block_param(bp_body, types::I64);
                // bp_next receives: (new_bin_h, new_data_ptr, new_len, new_cap)
                builder.append_block_param(bp_next, types::I64);
                builder.append_block_param(bp_next, pty);
                builder.append_block_param(bp_next, types::I64);
                builder.append_block_param(bp_next, types::I64);

                let n_phis = block_phis[b_idx].len();
                let lim_inv_idx = info.invariants.iter().position(|&r| r == bplan.limit).unwrap();

                builder.switch_to_block(uc);
                let uc_params: Vec<ClifVal> = builder.block_params(uc).to_vec();
                let uc_iv = uc_params[bplan.iv_phi_idx];
                let uc_lim = uc_params[n_phis + lim_inv_idx];
                let cond_lt = builder.ins().icmp(IntCC::UnsignedLessThan, uc_iv, uc_lim);
                let rem = builder.ins().isub(uc_lim, uc_iv);
                let enough_rem = builder.ins().icmp_imm(IntCC::UnsignedGreaterThanOrEqual, rem, 4);
                let cur_fuel = helpers.safepoint.counter.get(&mut builder);
                let batch_cost = 4 * bplan.iter_cost;
                let enough_fuel = builder.ins().icmp_imm(IntCC::SignedGreaterThanOrEqual, cur_fuel, batch_cost as i64);
                let ok1 = builder.ins().band(cond_lt, enough_rem);
                let mut ok = builder.ins().band(ok1, enough_fuel);
                for &g_reg in &bplan.small_u64_guards {
                    let g_val = if let Some(ii) = info.invariants.iter().position(|&r| r == g_reg) {
                        uc_params[n_phis + ii]
                    } else {
                        regs[g_reg.0][0]
                    };
                    let g_ok = builder.ins().icmp_imm(IntCC::UnsignedLessThan, g_val, 1i64 << 24);
                    ok = builder.ins().band(ok, g_ok);
                }
                builder.ins().brif(ok, bp_enter, &[], tail_entry, &uc_params);

                builder.switch_to_block(bp_enter);
                let bh0 = uc_params[bplan.bin_phi_idx];
                let hdrs0 = builder.ins().load(pty, MemFlags::trusted(), ctx_ptr, super::OFF_BINARY_HEADERS_PTR);
                let hoff0 = builder.ins().ishl_imm(bh0, 4);
                let hdr0 = builder.ins().iadd(hdrs0, hoff0);
                let dp0 = builder.ins().load(pty, MemFlags::trusted(), hdr0, 0);
                let len0 = builder.ins().load(types::I64, MemFlags::trusted(), hdr0, 8);
                let caps0 = builder.ins().load(pty, MemFlags::trusted(), ctx_ptr, super::OFF_BINARY_CAPS_PTR);
                let coff0 = builder.ins().ishl_imm(bh0, 3);
                let cap_addr0 = builder.ins().iadd(caps0, coff0);
                let cap0 = builder.ins().load(types::I64, MemFlags::trusted(), cap_addr0, 0);
                let mut enter_args = uc_params.clone();
                enter_args.push(dp0);
                enter_args.push(len0);
                enter_args.push(cap0);
                builder.ins().jump(bp_body, &enter_args);

                builder.switch_to_block(bp_body);
                let all_bp_params: Vec<ClifVal> = builder.block_params(bp_body).to_vec();
                let base_len = uc_params.len();
                let bp_dp = all_bp_params[base_len];
                let bp_len = all_bp_params[base_len + 1];
                let bp_cap = all_bp_params[base_len + 2];
                let bp_bh = all_bp_params[bplan.bin_phi_idx];
                let new_fuel = helpers.safepoint.counter.subtract(&mut builder, batch_cost);

                let mut vals: HashMap<Reg, ClifVal> = HashMap::new();
                let mut consts: HashMap<Reg, u64> = HashMap::new();
                for (pi, (dest, _)) in block_phis[b_idx].iter().enumerate() {
                    vals.insert(*dest, all_bp_params[pi]);
                }
                for (ii, &inv) in info.invariants.iter().enumerate() {
                    vals.insert(inv, all_bp_params[n_phis + ii]);
                    if let Some(c) = const_ints[inv.0] {
                        consts.insert(inv, c);
                    }
                }
                let chunk_bytes = 4 * bplan.push_count;
                let mut pushed_bytes: Vec<ClifVal> = Vec::with_capacity(chunk_bytes);
                for _iter_idx in 0..4usize {
                    for &(bi, oi, bp_val_reg) in &bplan.steps {
                        if let Some(vreg) = bp_val_reg {
                            pushed_bytes.push(vals[&vreg]);
                        } else {
                            emit_unroll_scalar_op(
                                &mut builder,
                                func,
                                &func.blocks[bi].operations[oi],
                                &mut vals,
                                &mut consts,
                                &u64_ranges,
                            );
                        }
                    }
                    let next_phis: Vec<ClifVal> = bplan
                        .latch_phi_sources
                        .iter()
                        .enumerate()
                        .map(|(pi, r)| if pi == bplan.bin_phi_idx { bp_bh } else { vals[r] })
                        .collect();
                    for ((dest, _), nv) in block_phis[b_idx].iter().zip(next_phis) {
                        vals.insert(*dest, nv);
                    }
                }
                let next_len = builder.ins().iadd_imm(bp_len, chunk_bytes as i64);
                let has_cap = builder.ins().icmp(IntCC::UnsignedLessThanOrEqual, next_len, bp_cap);
                let can_fast = if bplan.bytes_proven_u8 {
                    has_cap
                } else {
                    let mut or_all = pushed_bytes[0];
                    for &bv in &pushed_bytes[1..] {
                        or_all = builder.ins().bor(or_all, bv);
                    }
                    let bytes_ok = builder.ins().icmp_imm(IntCC::UnsignedLessThan, or_all, 256);
                    builder.ins().band(has_cap, bytes_ok)
                };
                builder.ins().brif(can_fast, bp_fast, &[], bp_slow, &[]);

                builder.switch_to_block(bp_fast);
                let dst = builder.ins().iadd(bp_dp, bp_len);
                for (bi, &bv) in pushed_bytes.iter().enumerate() {
                    builder.ins().istore8(MemFlags::trusted(), bv, dst, bi as i32);
                }
                builder.ins().jump(bp_next, &[bp_bh, bp_dp, next_len, bp_cap]);

                builder.switch_to_block(bp_slow);
                // Sync current length to header before helper call
                let shdrs = builder.ins().load(pty, MemFlags::trusted(), ctx_ptr, super::OFF_BINARY_HEADERS_PTR);
                let shoff = builder.ins().ishl_imm(bp_bh, 4);
                let shdr = builder.ins().iadd(shdrs, shoff);
                builder.ins().store(MemFlags::trusted(), bp_len, shdr, 8);
                let mut packed = builder.ins().iconst(types::I64, 0);
                let mut or_all = builder.ins().iconst(types::I64, 0);
                for (i, &bv) in pushed_bytes.iter().enumerate() {
                    or_all = builder.ins().bor(or_all, bv);
                    let masked = builder.ins().band_imm(bv, 0xff);
                    let shifted = if i == 0 { masked } else { builder.ins().ishl_imm(masked, (i * 8) as i64) };
                    packed = builder.ins().bor(packed, shifted);
                }
                let bad = builder.ins().icmp_imm(IntCC::UnsignedGreaterThan, or_all, 0xff);
                let bad_bit = builder.ins().ishl_imm(bad, 7);
                let len_const = builder.ins().iconst(types::I8, pushed_bytes.len() as i64);
                let len_and_bad = builder.ins().bor(len_const, bad_bit);
                let call = helpers.call_binary_push_u64(&mut builder, &[ctx_ptr, bp_bh, packed, len_and_bad]);
                let slow_h = builder.inst_results(call)[0];
                super::ops::check_ctx_fault(&mut builder, ctx_ptr, fault_block);
                let shdrs2 = builder.ins().load(pty, MemFlags::trusted(), ctx_ptr, super::OFF_BINARY_HEADERS_PTR);
                let shoff2 = builder.ins().ishl_imm(slow_h, 4);
                let shdr2 = builder.ins().iadd(shdrs2, shoff2);
                let sdp2 = builder.ins().load(pty, MemFlags::trusted(), shdr2, 0);
                let slen2 = builder.ins().load(types::I64, MemFlags::trusted(), shdr2, 8);
                let scaps2 = builder.ins().load(pty, MemFlags::trusted(), ctx_ptr, super::OFF_BINARY_CAPS_PTR);
                let scoff2 = builder.ins().ishl_imm(slow_h, 3);
                let scap_addr2 = builder.ins().iadd(scaps2, scoff2);
                let scap2 = builder.ins().load(types::I64, MemFlags::trusted(), scap_addr2, 0);
                builder.ins().jump(bp_next, &[slow_h, sdp2, slen2, scap2]);

                builder.switch_to_block(bp_next);
                let n_bh = builder.block_params(bp_next)[0];
                let n_dp = builder.block_params(bp_next)[1];
                let n_len = builder.block_params(bp_next)[2];
                let n_cap = builder.block_params(bp_next)[3];
                let mut next_params: Vec<ClifVal> = Vec::with_capacity(base_len + 3);
                for (pi, (dest, _)) in block_phis[b_idx].iter().enumerate() {
                    if pi == bplan.bin_phi_idx {
                        next_params.push(n_bh);
                    } else {
                        next_params.push(vals[dest]);
                    }
                }
                next_params.extend_from_slice(&all_bp_params[n_phis..base_len]);
                let ub_iv_next = next_params[bplan.iv_phi_idx];
                let ub_lim = all_bp_params[n_phis + lim_inv_idx];
                let rem_next = builder.ins().isub(ub_lim, ub_iv_next);
                let enough_rem_next = builder.ins().icmp_imm(IntCC::UnsignedGreaterThanOrEqual, rem_next, 4);
                let enough_fuel_next = builder.ins().icmp_imm(IntCC::SignedGreaterThanOrEqual, new_fuel, batch_cost as i64);
                let keep_going = builder.ins().band(enough_rem_next, enough_fuel_next);
                let mut body_next_params = next_params.clone();
                body_next_params.push(n_dp);
                body_next_params.push(n_len);
                body_next_params.push(n_cap);
                builder.ins().brif(keep_going, bp_body, &body_next_params, bp_exit, &[]);

                builder.switch_to_block(bp_exit);
                let bdirty_u = builder.ins().iconst(types::I8, 1);
                builder.ins().store(MemFlags::trusted(), bdirty_u, ctx_ptr, super::OFF_BINS_LEN_DIRTY);
                let ehdrs = builder.ins().load(pty, MemFlags::trusted(), ctx_ptr, super::OFF_BINARY_HEADERS_PTR);
                let ehoff = builder.ins().ishl_imm(n_bh, 4);
                let ehdr = builder.ins().iadd(ehdrs, ehoff);
                builder.ins().store(MemFlags::trusted(), n_len, ehdr, 8);
                builder.ins().jump(tail_entry, &next_params);

                builder.switch_to_block(tail_entry);
                let tail_params: Vec<ClifVal> = builder.block_params(tail_entry).to_vec();
                let _ = helpers.safepoint.counter.subtract(&mut builder, costs[b_idx]);
                builder.ins().jump(outer_header, &tail_params);
            } else if let (Some(uc), Some(splan)) = (info.unroll_check, info.scan_plan.as_ref()) {
                builder.ins().jump(uc, &entry_params);

                let scan_enter = builder.create_block();
                let scan_loop = builder.create_block();
                let scan_step = builder.create_block();
                let scan_finish = builder.create_block();
                let tail_entry = builder.create_block();
                let param_tys: Vec<cranelift_codegen::ir::Type> = builder
                    .block_params(uc)
                    .iter()
                    .map(|&v| builder.func.dfg.value_type(v))
                    .collect();
                for &ty in &param_tys {
                    builder.append_block_param(tail_entry, ty);
                }
                builder.append_block_param(scan_loop, types::I64);
                builder.append_block_param(scan_finish, types::I64);

                builder.switch_to_block(uc);
                let uc_params: Vec<ClifVal> = builder.block_params(uc).to_vec();
                let pos0 = uc_params[0];
                let cur_fuel = helpers.safepoint.counter.get(&mut builder);
                let has_pos = builder.ins().icmp_imm(IntCC::UnsignedGreaterThan, pos0, 0);
                let has_fuel = builder.ins().icmp_imm(IntCC::SignedGreaterThanOrEqual, cur_fuel, 2);
                let can_scan = builder.ins().band(has_pos, has_fuel);
                builder.ins().brif(can_scan, scan_enter, &[], tail_entry, &uc_params);

                builder.switch_to_block(scan_enter);
                builder.seal_block(scan_enter);
                let avail = builder.ins().iadd_imm(cur_fuel, -1);
                let use_pos = builder.ins().icmp(IntCC::UnsignedLessThanOrEqual, pos0, avail);
                let budget_steps = builder.ins().select(use_pos, pos0, avail);
                let stop_pos = builder.ins().isub(pos0, budget_steps);
                let pty = builder.func.dfg.value_type(ctx_ptr);
                let data_ptr = if let Some((_, _, _, _, _, sv_ptr, _, _, _)) = local_scratch_vec
                    .iter()
                    .chain(extra_cached_vecs.iter())
                    .find(|sv| sv.8.contains(&splan.vec_reg))
                {
                    builder.use_var(*sv_ptr)
                } else {
                    let hdrs = builder.ins().load(pty, MemFlags::trusted(), ctx_ptr, super::OFF_VEC_HEADERS_PTR);
                    let vh = regs[splan.vec_reg.0][0];
                    let hoff = builder.ins().ishl_imm(vh, 4);
                    let hdr = builder.ins().iadd(hdrs, hoff);
                    builder.ins().load(pty, MemFlags::trusted(), hdr, 0)
                };
                let key_val = if let Some(inv_idx) = info.invariants.iter().position(|&r| r == splan.key_reg) {
                    uc_params[1 + inv_idx]
                } else {
                    regs[splan.key_reg.0][0]
                };
                builder.ins().jump(scan_loop, &[pos0]);

                builder.switch_to_block(scan_loop);
                let p_cur = builder.block_params(scan_loop)[0];
                let p1 = builder.ins().iadd_imm(p_cur, -1);
                let off = builder.ins().ishl_imm(p1, 3);
                let addr = builder.ins().iadd(data_ptr, off);
                let elem = builder.ins().load(types::I64, MemFlags::trusted(), addr, 0);
                let keep_going = builder.ins().icmp(splan.cmp_cc, elem, key_val);
                builder.ins().brif(keep_going, scan_step, &[], scan_finish, &[p_cur]);

                builder.switch_to_block(scan_step);
                builder.seal_block(scan_step);
                let more = builder.ins().icmp(IntCC::NotEqual, p1, stop_pos);
                builder.ins().brif(more, scan_loop, &[p1], scan_finish, &[p1]);
                builder.seal_block(scan_loop);

                builder.switch_to_block(scan_finish);
                builder.seal_block(scan_finish);
                let final_p = builder.block_params(scan_finish)[0];
                let steps_done = builder.ins().isub(pos0, final_p);
                let rem_after = builder.ins().isub(cur_fuel, steps_done);
                helpers.safepoint.counter.set(&mut builder, rem_after);
                let mut finish_params = uc_params.clone();
                finish_params[0] = final_p;
                builder.ins().jump(tail_entry, &finish_params);

                builder.switch_to_block(tail_entry);
                builder.seal_block(tail_entry);
                let tail_params: Vec<ClifVal> = builder.block_params(tail_entry).to_vec();
                let _ = helpers.safepoint.counter.subtract(&mut builder, costs[b_idx]);
                builder.ins().jump(outer_header, &tail_params);
            } else {
                let _ = helpers.safepoint.counter.subtract(&mut builder, costs[b_idx]);
                builder.ins().jump(outer_header, &entry_params);
            }

            // outer_header (loop depth 1) dominates inner_header (loop depth 2) and holds the
            // cold safepoint call so the inner loop has zero clobbering calls.
            builder.switch_to_block(outer_header);
            let outer_params: Vec<ClifVal> = builder.block_params(outer_header).to_vec();
            let cur_fuel = helpers.safepoint.counter.get(&mut builder);
            let need_sp = builder.ins().icmp_imm(IntCC::SignedLessThan, cur_fuel, 0);
            let sp_block = builder.create_block();
            builder.set_cold_block(sp_block);
            builder.ins().brif(need_sp, sp_block, &[], inner_header, &outer_params);

            builder.switch_to_block(sp_block);
            let sp_slot = (!outer_params.is_empty()).then(|| {
                let ss = builder.create_sized_stack_slot(StackSlotData::new(
                    StackSlotKind::ExplicitSlot,
                    (outer_params.len() * 8) as u32,
                    3,
                ));
                for (idx, &val) in outer_params.iter().enumerate() {
                    builder.ins().stack_store(val, ss, (idx * 8) as i32);
                }
                ss
            });
            let sp_call = helpers.safepoint.call(&mut builder, &[ctx_ptr]);
            let sp_status = builder.inst_results(sp_call)[0];
            let sp_failed = builder.ins().icmp_imm(IntCC::NotEqual, sp_status, 0);
            let sp_ok = builder.create_block();
            builder.set_cold_block(sp_ok);
            builder.ins().brif(sp_failed, fault_block, &[sp_status], sp_ok, &[]);
            builder.switch_to_block(sp_ok);
            let reloaded_params: Vec<ClifVal> = if let Some(ss) = sp_slot {
                outer_params
                    .iter()
                    .enumerate()
                    .map(|(idx, &val)| {
                        let ty = builder.func.dfg.value_type(val);
                        builder.ins().stack_load(ty, ss, (idx * 8) as i32)
                    })
                    .collect()
            } else {
                Vec::new()
            };
            builder.ins().jump(inner_header, &reloaded_params);

            builder.switch_to_block(inner_header);
            inner_header
        } else {
            builder.switch_to_block(cb);
            cb
        };

        // Bind Phi results from this block's parameters.
        let cb_params: Vec<ClifVal> = builder.block_params(body_block).to_vec();
        let mut phi_cursor = 0usize;
        for (dest, sources) in &block_phis[b_idx] {
            let n = ShapeLayout::of(&func.kinds[dest.0]).ok_or("unsupported phi shape")?.slots.len();
            regs[dest.0] = cb_params[phi_cursor..phi_cursor + n].to_vec();
            phi_cursor += n;
            if func.kinds[dest.0] == ValueShape::Binary {
                let mut non_self = sources.iter().filter(|(_, r)| r != dest);
                if let (Some((_, first)), None) = (non_self.next(), non_self.next()) {
                    if !entry_bin_hdrs.contains_key(dest) {
                        if let Some(&pair) = entry_bin_hdrs.get(first) {
                            entry_bin_hdrs.insert(*dest, pair);
                        }
                    }
                    if ephemeral_packed_regs.contains(dest) {
                        if let Some(&(_, blen)) = ephemeral_packed_bins.get(first) {
                            ephemeral_packed_bins.insert(*dest, (regs[dest.0][0], blen));
                        }
                    }
                }
            }
        }
        if let Some(info) = split_loops.get(&b_idx) {
            if !info.invariants.is_empty() {
                // Restore any previous loop's invariants before recording orig for this loop.
                if let Some((_, ref prev)) = saved_inv_regs {
                    for (r, orig, _) in prev {
                        regs[r.0] = orig.clone();
                    }
                }
                let mut saved = Vec::with_capacity(info.invariants.len());
                for &inv in &info.invariants {
                    let n = ShapeLayout::of(&func.kinds[inv.0]).ok_or("unsupported inv shape")?.slots.len();
                    let promoted = cb_params[phi_cursor..phi_cursor + n].to_vec();
                    saved.push((inv, regs[inv.0].clone(), promoted.clone()));
                    regs[inv.0] = promoted;
                    phi_cursor += n;
                }
                saved_inv_regs = Some((info.loop_set.clone(), saved));
            }
        }

        // Inlined BEAM-style reduction counter check at function entry and loop headers.
        if b_idx == 0 && predecessors[0] == 0 {
            if let Some(table) = &subtrees {
                table.emit(&mut builder, ctx_ptr, regs[func.parameters[0].0][0], depth_rem, fuel);
            }
        }
        if !has_fault_targets && mod_ptr_ty == types::I64 {
            if let Some(scan) = super::reverse_scan::Scan::recognize(func, b_idx, &costs, &predecessors) {
                scan.emit(&mut builder, ctx_ptr, &mut regs, fuel);
            }
        }
        if costs[b_idx] != 0 && !split_loops.contains_key(&b_idx) {
            charge_block(&mut builder, ctx_ptr, costs[b_idx], helpers.safepoint, fault_block);
        }
        let local_fb = mir_block.fault_target.map(|_| {
            let fb = builder.create_block();
            builder.set_cold_block(fb);
            builder.append_block_param(fb, types::I8);
            fb
        });
        let block_op_fault_block = local_fb.unwrap_or(fault_block);
        let required_on_fault = mir_block
            .fault_target
            .map_or(0usize, |ft| min_fault_edge_ready_op(func, b_idx, ft.0));
        let op_fault_block = block_op_fault_block;
        struct PendingBinary {
            reg: Reg,
            base: Option<ClifVal>,
            bytes: Vec<ClifVal>,
        }
        let pack_pending_bytes = |builder: &mut FunctionBuilder, bytes: &[ClifVal]| -> (ClifVal, ClifVal) {
            let mut packed = builder.ins().band_imm(bytes[0], 0xff);
            let mut or_all = bytes[0];
            for (idx, &b) in bytes.iter().enumerate().skip(1) {
                or_all = builder.ins().bor(or_all, b);
                let masked = builder.ins().band_imm(b, 0xff);
                let shifted = builder.ins().ishl_imm(masked, (idx * 8) as i64);
                packed = builder.ins().bor(packed, shifted);
            }
            let bad = builder.ins().icmp_imm(IntCC::UnsignedGreaterThan, or_all, 255);
            let bad_bit = builder.ins().ishl_imm(bad, 7);
            let len_const = builder.ins().iconst(types::I8, bytes.len() as i64);
            let len_and_bad = builder.ins().bor(len_const, bad_bit);
            (packed, len_and_bad)
        };
        let flush_pending_binary = |builder: &mut FunctionBuilder,
                                     helpers: &mut RuntimeHelperRefs<'_>,
                                     pending: &mut Option<PendingBinary>,
                                     regs: &mut [Vec<ClifVal>],
                                     cur_fb: Block| {
            let Some(pb) = pending.take() else { return; };
            let out_h = match (pb.base, pb.bytes.len()) {
                (None, 0) => {
                    let call = helpers.call_binary_new(builder, &[ctx_ptr]);
                    let h = builder.inst_results(call)[0];
                    super::ops::check_ctx_fault(builder, ctx_ptr, cur_fb);
                    h
                }
                (None, _) => {
                    let (packed, len_and_bad) = pack_pending_bytes(builder, &pb.bytes);
                    let call = helpers.call_binary_from_u64(builder, &[ctx_ptr, packed, len_and_bad]);
                    let h = builder.inst_results(call)[0];
                    super::ops::check_ctx_fault(builder, ctx_ptr, cur_fb);
                    h
                }
                (Some(h), k) => {
                    let (packed, len_and_bad) = pack_pending_bytes(builder, &pb.bytes);
                    let ptr_ty = builder.func.dfg.value_type(ctx_ptr);
                    let byte_ok = builder.ins().icmp_imm(IntCC::UnsignedLessThan, len_and_bad, 0x80);
                    let hdrs = builder.ins().load(ptr_ty, MemFlags::trusted(), ctx_ptr, super::OFF_BINARY_HEADERS_PTR);
                    let hdr_off = builder.ins().ishl_imm(h, 4);
                    let hdr = builder.ins().iadd(hdrs, hdr_off);
                    let len = builder.ins().load(types::I64, MemFlags::trusted(), hdr, 8);
                    let caps = builder.ins().load(ptr_ty, MemFlags::trusted(), ctx_ptr, super::OFF_BINARY_CAPS_PTR);
                    let cap_off = builder.ins().ishl_imm(h, 3);
                    let cap_addr = builder.ins().iadd(caps, cap_off);
                    let cap = builder.ins().load(types::I64, MemFlags::trusted(), cap_addr, 0);
                    let next_len = builder.ins().iadd_imm(len, k as i64);
                    let has_cap = builder.ins().icmp(IntCC::UnsignedLessThanOrEqual, next_len, cap);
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
                    match k {
                        1 => { builder.ins().istore8(MemFlags::trusted(), pb.bytes[0], dst, 0); }
                        2 => { builder.ins().istore16(MemFlags::trusted(), packed, dst, 0); }
                        4 => { builder.ins().istore32(MemFlags::trusted(), packed, dst, 0); }
                        8 => { builder.ins().store(MemFlags::trusted(), packed, dst, 0); }
                        _ => {
                            for (i, &b) in pb.bytes.iter().enumerate() {
                                builder.ins().istore8(MemFlags::trusted(), b, dst, i as i32);
                            }
                        }
                    }
                    builder.ins().store(MemFlags::trusted(), next_len, hdr, 8);
                    let bdirty_c = builder.ins().iconst(types::I8, 1);
                    builder.ins().store(MemFlags::trusted(), bdirty_c, ctx_ptr, super::OFF_BINS_LEN_DIRTY);
                    builder.ins().jump(done_blk, &[h]);

                    builder.switch_to_block(slow_blk);
                    let call = helpers.call_binary_push_u64(builder, &[ctx_ptr, h, packed, len_and_bad]);
                    let slow_h = builder.inst_results(call)[0];
                    super::ops::check_ctx_fault(builder, ctx_ptr, cur_fb);
                    builder.ins().jump(done_blk, &[slow_h]);

                    builder.switch_to_block(done_blk);
                    builder.block_params(done_blk)[0]
                }
            };
            regs[pb.reg.0] = vec![out_h];
        };
        let mut pending_bin: Option<PendingBinary> = None;
        let mut deferred_bins: HashMap<Reg, Vec<ClifVal>> = HashMap::new();
        let mut appended_len = None;
        let mut admitted_leaf_bytes = None;
        let mut loaded_elem: HashMap<(Reg, Reg), Reg> = HashMap::new();
        let mut block_bin_hdrs: HashMap<Reg, (ClifVal, ClifVal)> = HashMap::new();
        let dispatch_plan = dispatch_plans.get(&b_idx);
        let op_limit = dispatch_plan.map_or(mir_block.operations.len(), |p| p.keep_ops);
        let deferrable_bin_rhs: std::collections::HashSet<Reg> = if mir_block.operations[..op_limit]
            .iter()
            .any(|op| matches!(op, Op::BinaryConcat { .. }))
        {
            let mut use_counts: HashMap<Reg, usize> = HashMap::new();
            for b in &func.blocks {
                for o in &b.operations {
                    for r in celc_mir::nested::operand_iter(o) {
                        if func.kinds[r.0] == ValueShape::Binary {
                            *use_counts.entry(r).or_insert(0) += 1;
                        }
                    }
                }
                let mut exit_bins = Vec::new();
                collect_exit_binary_reads(func, &b.exit, &mut exit_bins);
                for r in exit_bins {
                    *use_counts.entry(r).or_insert(0) += 2;
                }
            }
            let ops_slice = &mir_block.operations[..op_limit];
            let mut rhs_set = std::collections::HashSet::new();
            for (ci, cop) in ops_slice.iter().enumerate() {
                if let Op::BinaryConcat { right, .. } = cop {
                    if use_counts.get(right).copied().unwrap_or(0) != 1 {
                        continue;
                    }
                    let mut def_idx = None;
                    for (j, jop) in ops_slice[..ci].iter().enumerate() {
                        if celc_mir::nested::defined_register_iter(jop).any(|r| r == *right) {
                            def_idx = Some(j);
                            break;
                        }
                    }
                    let Some(di) = def_idx else { continue; };
                    let pure_between = ops_slice[di + 1..ci].iter().all(|mid| match mid {
                        Op::Const { .. }
                        | Op::BinaryNew { .. }
                        | Op::BinaryPush { .. }
                        | Op::Clone { .. } => true,
                        Op::Unary { op: celc_mir::nested::Unary::ToU64Bits | celc_mir::nested::Unary::BitNot | celc_mir::nested::Unary::Not, .. } => true,
                        Op::Binary { dest, op: bin_op, right: br, .. } => {
                            safe_midpoint_ops.contains(dest)
                                || match bin_op {
                                    celc_mir::nested::Binary::Bits(b) if !b.is_shift() => true,
                                    celc_mir::nested::Binary::Bits(_) => const_ints[br.0].is_some_and(|n| n < 64),
                                    _ => false,
                                }
                        }
                        _ => false,
                    });
                    if pure_between {
                        rhs_set.insert(*right);
                    }
                }
            }
            rhs_set
        } else {
            std::collections::HashSet::new()
        };
        for (op_idx, op) in mir_block.operations[..op_limit].iter().enumerate() {
            let op_fault_block = if op_idx < required_on_fault {
                fault_block
            } else {
                block_op_fault_block
            };
            if let Some(pb) = pending_bin.as_ref() {
                let keep_pending = match op {
                    Op::BinaryPush { source, value, .. } => {
                        *source == pb.reg
                            && pb.bytes.len() < 8
                            && matches!(func.kinds[value.0], ValueShape::U64 | ValueShape::I64)
                            && vector_plan.as_ref().is_some_and(|p| p.moves_update_source(b_idx, op_idx))
                    }
                    Op::BinaryConcat { dest, left, right } => {
                        !fused_const_bin_concats.contains_key(&dest.0)
                            && !ephemeral_blobs.contains_key(&dest.0)
                            && *left == pb.reg
                            && *right != pb.reg
                            && pb.base.is_none()
                            && !pb.bytes.is_empty()
                            && vector_plan.as_ref().is_some_and(|p| p.moves_update_source(b_idx, op_idx))
                    }
                    Op::Const { .. } => true,
                    Op::Binary { op: bin_op, left, right, .. }
                        if *left != pb.reg && *right != pb.reg =>
                    {
                        match bin_op {
                            celc_mir::nested::Binary::Bits(b) if !b.is_shift() => true,
                            celc_mir::nested::Binary::Bits(_) => {
                                const_ints[right.0].is_some_and(|n| n < 64)
                            }
                            celc_mir::nested::Binary::Divide | celc_mir::nested::Binary::Remainder => {
                                func.kinds[left.0] == ValueShape::U64
                                    && const_ints[right.0].is_some_and(|n| n != 0)
                            }
                            _ => false,
                        }
                    }
                    Op::Unary { op: uop, value, .. }
                        if *value != pb.reg
                            && (func.kinds[value.0] == ValueShape::U64
                                || matches!(uop, celc_mir::nested::Unary::ToU64Bits)) => true,
                    _ => false,
                };
                if !keep_pending {
                    if pending_bin.as_ref().is_some_and(|pb| {
                        pb.base.is_none()
                            && !pb.bytes.is_empty()
                            && deferrable_bin_rhs.contains(&pb.reg)
                    }) {
                        let pb = pending_bin.take().unwrap();
                        deferred_bins.insert(pb.reg, pb.bytes);
                    } else {
                        flush_pending_binary(&mut builder, &mut helpers, &mut pending_bin, &mut regs, op_fault_block);
        for (d_reg, d_bytes) in deferred_bins.drain() {
            let (packed, len_and_bad) = pack_pending_bytes(&mut builder, &d_bytes);
            let call = helpers.call_binary_from_u64(&mut builder, &[ctx_ptr, packed, len_and_bad]);
            let h = builder.inst_results(call)[0];
            super::ops::check_ctx_fault(&mut builder, ctx_ptr, op_fault_block);
            regs[d_reg.0] = vec![h];
        }
                    }
                }
            }
            if !deferred_bins.is_empty() {
                let will_fuse = matches!(
                    op,
                    Op::BinaryConcat { dest, left, right }
                        if !fused_const_bin_concats.contains_key(&dest.0)
                            && !ephemeral_blobs.contains_key(&dest.0)
                            && pending_bin.as_ref().is_some_and(|pb| pb.reg == *left && pb.base.is_none() && !pb.bytes.is_empty())
                            && *right != *left
                            && deferred_bins.contains_key(right)
                            && vector_plan.as_ref().is_some_and(|p| p.moves_update_source(b_idx, op_idx))
                );
                if !will_fuse {
                    for r in celc_mir::nested::operand_iter(op) {
                        if let Some(d_bytes) = deferred_bins.remove(&r) {
                            let (packed, len_and_bad) = pack_pending_bytes(&mut builder, &d_bytes);
                            let call = helpers.call_binary_from_u64(&mut builder, &[ctx_ptr, packed, len_and_bad]);
                            let h = builder.inst_results(call)[0];
                            super::ops::check_ctx_fault(&mut builder, ctx_ptr, op_fault_block);
                            regs[r.0] = vec![h];
                        }
                    }
                }
            }
            if matches!(op, Op::Call { .. } | Op::CallUnit { .. }) {
                loaded_elem.clear();
            }
            if let Some(cached) = cached_inline_frame {
                let op_alloc_free = match op {
                    Op::Phi { .. } | Op::Binary { .. } | Op::Unary { .. }
                    | Op::Equal { .. } | Op::Record { .. } | Op::Field { .. }
                    | Op::Test { .. } | Op::Extract { .. } | Op::Len { .. } => true,
                    Op::Const { dest, .. } | Op::Make { dest, .. } => {
                        !super::has_indirect_enum_variant(&func.kinds[dest.0])
                    }
                    Op::Array { dest, .. } | Op::WithIndex { dest, .. } => {
                        matches!(&func.kinds[dest.0], ValueShape::Array(e, n) if super::is_inline_array(e, *n))
                    }
                    Op::Clone { dest, source } => {
                        (func.kinds[source.0].is_copy_value()
                            && !super::needs_deep_clone(&func.kinds[source.0]))
                            || elided_clones.contains(dest)
                    }
                    Op::Index { source, .. } => match &func.kinds[source.0] {
                        ValueShape::Binary => true,
                        ValueShape::Vector(e) | ValueShape::Array(e, _) | ValueShape::Slice(e) => {
                            e.is_copy_value()
                        }
                        _ => false,
                    },
                    Op::Slice { .. } => binary_slice_plan.ephemeral.contains(&(b_idx, op_idx)),
                    Op::Call { dest, name, .. } => functions
                        .get(name.as_str())
                        .is_some_and(|leaf| {
                            inline_leaf_cost(leaf, functions).is_some_and(|c| c <= inline_budget)
                                && (leaf_is_alloc_free(leaf, functions)
                                    || ephemeral_packed_regs.contains(dest))
                        }),
                    _ => false,
                };
                if !op_alloc_free {
                    let zero = builder.ins().iconst(types::I64, 0);
                    builder.def_var(cached, zero);
                }
            }
            // Only consecutive inlined allocation-free calls share admission.
            // Any other instruction or block boundary forgets the credit.
            let previous_leaf = admitted_leaf_bytes.take();
            if let (Some((vector, length)), Op::Len { dest, source }) = (appended_len.take(), op) {
                if *source == vector {
                    regs[dest.0] = vec![length];
                    continue;
                }
            }
            if let Some(&(ss, slot_idx)) = param_fold_const_slots.get(&(b_idx, op_idx)) {
                if let Op::Const { dest, .. } = op {
                    let raw = builder.ins().stack_load(types::I64, ss, (slot_idx * 8) as i32);
                    let val = match func.kinds[dest.0] {
                        ValueShape::Bool => builder.ins().ireduce(types::I8, raw),
                        _ => raw,
                    };
                    regs[dest.0] = vec![val];
                    const_ints[dest.0] = None;
                    continue;
                }
            }
            match op {
                Op::Phi { .. } => {}
                Op::Test { dest, source, variant } if const_tags[source.0].is_some() => {
                    if let Some((tag, _)) = ShapeLayout::variant_info(&func.kinds[source.0], *variant) {
                        let matched = u64::from(const_tags[source.0] == Some(u64::from(tag)));
                        regs[dest.0] = vec![builder.ins().iconst(types::I8, matched as i64)];
                        const_ints[dest.0] = Some(matched);
                        continue;
                    }
                }
                Op::Extract { dest, source, variant }
                    if const_tags[source.0].is_some()
                        && !super::is_niche_option(&func.kinds[source.0])
                        && !super::has_indirect_enum_variant(&func.kinds[source.0]) =>
                {
                    if let Some((tag, Some(p_shape))) = ShapeLayout::variant_info(&func.kinds[source.0], *variant) {
                        if const_tags[source.0] == Some(u64::from(tag)) {
                            if let Some(p_layout) = ShapeLayout::of(p_shape) {
                                let vals = regs[source.0][1..1 + p_layout.slots.len()]
                                    .iter()
                                    .zip(p_layout.slots.iter().copied())
                                    .map(|(&raw, ty)| super::ops::unpack_slot_from_i64(&mut builder, raw, ty))
                                    .collect();
                                regs[dest.0] = vals;
                                continue;
                            }
                        }
                    }
                }
                Op::Binary { dest, .. } if skip_div_rems.contains(dest) => {}
                Op::Equal { dest, .. } | Op::Binary { dest, .. } if div_cmps.contains_key(dest) => {
                    let &(lhs, d, invert) = div_cmps.get(dest).unwrap();
                    regs[dest.0] = vec![super::ops::lower_u64_divisible_by_const(
                        &mut builder,
                        regs[lhs.0][0],
                        d,
                        invert,
                    )];
                }
                Op::Binary { dest, op, left, right }
                    if func.kinds[dest.0] == ValueShape::U64
                        && matches!(op, celc_mir::nested::Binary::Remainder | celc_mir::nested::Binary::Divide)
                        && u64_ranges.regs.get(left.0).copied().flatten().zip(const_ints[right.0]).is_some_and(|((_, l_hi), d)| d > l_hi) =>
                {
                    if *op == celc_mir::nested::Binary::Remainder {
                        regs[dest.0] = vec![regs[left.0][0]];
                        const_ints[dest.0] = const_ints[left.0];
                    } else {
                        regs[dest.0] = vec![builder.ins().iconst(types::I64, 0)];
                        const_ints[dest.0] = Some(0);
                    }
                }
                Op::Binary { dest, op, left, right } if safe_midpoint_ops.contains(dest) => {
                    let a = regs[left.0][0];
                    let b = regs[right.0][0];
                    let value = match op {
                        celc_mir::nested::Binary::Add => builder.ins().iadd(a, b),
                        celc_mir::nested::Binary::Subtract => builder.ins().isub(a, b),
                        celc_mir::nested::Binary::Multiply => builder.ins().imul(a, b),
                        celc_mir::nested::Binary::Divide | celc_mir::nested::Binary::Remainder => {
                            let fits_u32 = const_ints[right.0].is_none()
                                && u64_ranges.regs.get(left.0).copied().flatten().is_some_and(|(_, hi)| hi <= u64::from(u32::MAX))
                                && u64_ranges.regs.get(right.0).copied().flatten().is_some_and(|(_, hi)| hi <= u64::from(u32::MAX));
                            if fits_u32 {
                                let a32 = builder.ins().ireduce(types::I32, a);
                                let b32 = builder.ins().ireduce(types::I32, b);
                                let r32 = if *op == celc_mir::nested::Binary::Divide {
                                    builder.ins().udiv(a32, b32)
                                } else {
                                    builder.ins().urem(a32, b32)
                                };
                                builder.ins().uextend(types::I64, r32)
                            } else {
                                super::ops::lower_unchecked_u64_div_rem(&mut builder, *op, a, b, const_ints[right.0])
                            }
                        }
                        celc_mir::nested::Binary::Bits(celc_parser::bitwise::Bitwise::Left) => builder.ins().ishl(a, b),
                        celc_mir::nested::Binary::Bits(celc_parser::bitwise::Bitwise::Right) => builder.ins().ushr(a, b),
                        _ => unreachable!("safe_ops only admits proven-safe integer arithmetic/shifts"),
                    };
                    regs[dest.0] = vec![value];
                }
                Op::VecPush { dest, source, value } if local_scratch_vec.iter().chain(extra_cached_vecs.iter()).any(|sv| sv.8.contains(source)) => {
                    if let Some(st) = jit_stats.as_mut() { st.push_total += 1; st.push_inlined += 1; }
                    let (_, _, _, _, sv_handle, sv_ptr, sv_len, sv_cap, _) = local_scratch_vec.iter().chain(extra_cached_vecs.iter()).find(|sv| sv.8.contains(source)).unwrap();
                    let layout = ShapeLayout::of(&func.kinds[value.0]).ok_or("unsupported vec element")?;
                    let n_slots = layout.slots.len();
                    let ptr_ty = builder.func.dfg.value_type(ctx_ptr);
                    let len = builder.use_var(*sv_len);
                    let cap = builder.use_var(*sv_cap);
                    let has_cap = builder.ins().icmp(IntCC::UnsignedLessThan, len, cap);
                    let fast_blk = builder.create_block();
                    let slow_blk = builder.create_block();
                    builder.set_cold_block(slow_blk);
                    let done_blk = builder.create_block();
                    builder.ins().brif(has_cap, fast_blk, &[], slow_blk, &[]);
                    builder.switch_to_block(fast_blk);
                    let data_ptr = builder.use_var(*sv_ptr);
                    let byte_stride = (n_slots as i64) * 8;
                    let elem_off = if (byte_stride as u64).is_power_of_two() {
                        builder.ins().ishl_imm(len, (byte_stride as u64).trailing_zeros() as i64)
                    } else {
                        builder.ins().imul_imm(len, byte_stride)
                    };
                    let dst = builder.ins().iadd(data_ptr, elem_off);
                    for (i, (&val, &ty)) in regs[value.0].iter().zip(layout.slots.iter()).enumerate() {
                        let packed = pack_slot_to_i64(&mut builder, val, ty);
                        builder.ins().store(MemFlags::trusted(), packed, dst, (i as i32) * 8);
                    }
                    let next_len = builder.ins().iadd_imm(len, 1);
                    builder.def_var(*sv_len, next_len);
                    builder.ins().jump(done_blk, &[]);
                    builder.switch_to_block(slow_blk);
                    let h = builder.ins().stack_load(types::I64, *sv_handle, 0);
                    let hdrs0 = builder.ins().load(ptr_ty, MemFlags::trusted(), ctx_ptr, super::OFF_VEC_HEADERS_PTR);
                    let hdr_off0 = builder.ins().ishl_imm(h, 4);
                    let hdr0 = builder.ins().iadd(hdrs0, hdr_off0);
                    builder.ins().istore32(MemFlags::trusted(), len, hdr0, 8);
                    store_slots(&mut builder, ctx_ptr, OFF_VEC_TMP, &regs[value.0], &layout.slots);
                    let call = helpers.call_vec_push_tmp_len(&mut builder, &[ctx_ptr, h]);
                    let slow_len = builder.inst_results(call)[0];
                    super::ops::check_ctx_fault(&mut builder, ctx_ptr, op_fault_block);
                    let hdrs1 = builder.ins().load(ptr_ty, MemFlags::trusted(), ctx_ptr, super::OFF_VEC_HEADERS_PTR);
                    let hdr1 = builder.ins().iadd(hdrs1, hdr_off0);
                    let new_ptr = builder.ins().load(ptr_ty, MemFlags::trusted(), hdr1, 0);
                    let new_cap = builder.ins().uload32(MemFlags::trusted(), hdr1, 12);
                    builder.def_var(*sv_ptr, new_ptr);
                    builder.def_var(*sv_len, slow_len);
                    builder.def_var(*sv_cap, new_cap);
                    builder.ins().jump(done_blk, &[]);
                    builder.switch_to_block(done_blk);
                    appended_len = Some((*dest, builder.use_var(*sv_len)));
                    regs[dest.0] = vec![builder.ins().iconst(types::I64, 0)];
                }
                Op::Len { dest, source } if local_scratch_vec.iter().chain(extra_cached_vecs.iter()).any(|sv| sv.8.contains(source)) => {
                    let (_, _, _, _, _, _, sv_len, _, _) = local_scratch_vec.iter().chain(extra_cached_vecs.iter()).find(|sv| sv.8.contains(source)).unwrap();
                    regs[dest.0] = vec![builder.use_var(*sv_len)];
                }
                Op::WithIndex { dest, source, index, value } if local_scratch_vec.iter().chain(extra_cached_vecs.iter()).any(|sv| sv.8.contains(source)) => {
                    let (_, _, _, _, _, sv_ptr, sv_len, _, _) = local_scratch_vec.iter().chain(extra_cached_vecs.iter()).find(|sv| sv.8.contains(source)).unwrap();
                    let layout = ShapeLayout::of(&func.kinds[value.0]).ok_or("unsupported vec element")?;
                    let n_slots = layout.slots.len();
                    let idx_val = regs[index.0][0];
                    if !loaded_elem.contains_key(&(*source, *index)) && !guarded_indices.contains_key(dest) && !guarded_safe_ops.is_some_and(|gs| gs.contains(dest)) {
                        let len = builder.use_var(*sv_len);
                        let oob = builder.ins().icmp(IntCC::UnsignedGreaterThanOrEqual, idx_val, len);
                        super::ops::trap_if(&mut builder, oob, op_fault_block, super::FAULT_BOUNDS);
                    }
                    let data_ptr = builder.use_var(*sv_ptr);
                    let byte_stride = (n_slots as i64) * 8;
                    let elem_off = if (byte_stride as u64).is_power_of_two() {
                        builder.ins().ishl_imm(idx_val, (byte_stride as u64).trailing_zeros() as i64)
                    } else {
                        builder.ins().imul_imm(idx_val, byte_stride)
                    };
                    let dst = builder.ins().iadd(data_ptr, elem_off);
                    for (i, (&val, &ty)) in regs[value.0].iter().zip(layout.slots.iter()).enumerate() {
                        let packed = pack_slot_to_i64(&mut builder, val, ty);
                        builder.ins().store(MemFlags::trusted(), packed, dst, (i as i32) * 8);
                    }
                    loaded_elem.retain(|(v, _), _| *v != *source);
                    regs[dest.0] = vec![builder.ins().iconst(types::I64, 0)];
                }
                Op::VecPush { dest, source, value } if regs[value.0].len() > 1 &&
                    vector_plan.as_ref().is_some_and(|plan| plan.moves_update_source(b_idx, op_idx)) => {
                    if let Some(st) = jit_stats.as_mut() { st.push_total += 1; st.push_inlined += 1; }
                    let layout = ShapeLayout::of(&func.kinds[value.0]).ok_or("unsupported vec element")?;
                    let n_slots = layout.slots.len();
                    let handle = regs[source.0][0];
                    let ptr_ty = builder.func.dfg.value_type(ctx_ptr);
                    let hdrs = builder.ins().load(ptr_ty, MemFlags::trusted(), ctx_ptr, super::OFF_VEC_HEADERS_PTR);
                    let hdr_off = builder.ins().ishl_imm(handle, 4);
                    let hdr = builder.ins().iadd(hdrs, hdr_off);
                    let len = builder.ins().uload32(MemFlags::trusted(), hdr, 8);
                    let cap = builder.ins().uload32(MemFlags::trusted(), hdr, 12);
                    let has_cap = builder.ins().icmp(IntCC::UnsignedLessThan, len, cap);
                    let fast_blk = builder.create_block();
                    let slow_blk = builder.create_block();
                    builder.set_cold_block(slow_blk);
                    let done_blk = builder.create_block();
                    builder.append_block_param(done_blk, types::I64);
                    builder.ins().brif(has_cap, fast_blk, &[], slow_blk, &[]);
                    builder.switch_to_block(fast_blk);
                    let data_ptr = builder.ins().load(ptr_ty, MemFlags::trusted(), hdr, 0);
                    let byte_stride = (n_slots as i64) * 8;
                    let elem_off = if (byte_stride as u64).is_power_of_two() {
                        builder.ins().ishl_imm(len, (byte_stride as u64).trailing_zeros() as i64)
                    } else {
                        builder.ins().imul_imm(len, byte_stride)
                    };
                    let dst = builder.ins().iadd(data_ptr, elem_off);
                    for (i, (&val, &ty)) in regs[value.0].iter().zip(layout.slots.iter()).enumerate() {
                        let packed = pack_slot_to_i64(&mut builder, val, ty);
                        builder.ins().store(MemFlags::trusted(), packed, dst, (i as i32) * 8);
                    }
                    let next_len = builder.ins().iadd_imm(len, 1);
                    builder.ins().istore32(MemFlags::trusted(), next_len, hdr, 8);
                    let vdirty_l = builder.ins().iconst(types::I8, 1);
                    builder.ins().store(MemFlags::trusted(), vdirty_l, ctx_ptr, super::OFF_VECS_LEN_DIRTY);
                    builder.ins().jump(done_blk, &[next_len]);
                    builder.switch_to_block(slow_blk);
                    store_slots(&mut builder, ctx_ptr, OFF_VEC_TMP, &regs[value.0], &layout.slots);
                    let call = helpers.call_vec_push_tmp_len(&mut builder, &[ctx_ptr, handle]);
                    let slow_len = builder.inst_results(call)[0];
                    super::ops::check_ctx_fault(&mut builder, ctx_ptr, op_fault_block);
                    builder.ins().jump(done_blk, &[slow_len]);
                    builder.switch_to_block(done_blk);
                    appended_len = Some((*dest, builder.block_params(done_blk)[0]));
                    regs[dest.0] = vec![handle];
                }
                Op::BinaryNew { dest } => {
                    pending_bin = Some(PendingBinary {
                        reg: *dest,
                        base: None,
                        bytes: Vec::with_capacity(8),
                    });
                }
                Op::BinaryPush { dest, source, value }
                    if pending_bin.as_ref().is_some_and(|pb| pb.reg == *source && pb.bytes.len() < 8)
                        && matches!(func.kinds[value.0], ValueShape::U64 | ValueShape::I64)
                        && vector_plan.as_ref().is_some_and(|p| p.moves_update_source(b_idx, op_idx)) =>
                {
                    let pb = pending_bin.as_mut().unwrap();
                    pb.bytes.push(regs[value.0][0]);
                    pb.reg = *dest;
                }
                Op::BinaryPush { dest, source, value }
                    if pending_bin.is_none()
                        && matches!(func.kinds[value.0], ValueShape::U64 | ValueShape::I64)
                        && vector_plan.as_ref().is_some_and(|p| p.moves_update_source(b_idx, op_idx)) =>
                {
                    pending_bin = Some(PendingBinary {
                        reg: *dest,
                        base: Some(regs[source.0][0]),
                        bytes: vec![regs[value.0][0]],
                    });
                }
                Op::BinaryConcat { dest, left, right }
                    if !fused_const_bin_concats.contains_key(&dest.0)
                        && !ephemeral_blobs.contains_key(&dest.0)
                        && pending_bin.as_ref().is_some_and(|pb| pb.reg == *left && pb.base.is_none() && !pb.bytes.is_empty())
                        && *right != *left
                        && vector_plan.as_ref().is_some_and(|p| p.moves_update_source(b_idx, op_idx)) =>
                {
                    if let Some(r_bytes) = deferred_bins.remove(right) {
                        let pb = pending_bin.as_mut().unwrap();
                        if pb.bytes.len() + r_bytes.len() <= 8 {
                            pb.bytes.extend(r_bytes);
                            pb.reg = *dest;
                        } else {
                            let pb = pending_bin.take().unwrap();
                            let (r_packed, r_len_bad) = pack_pending_bytes(&mut builder, &r_bytes);
                            let r_call = helpers.call_binary_from_u64(&mut builder,
                                &[ctx_ptr, r_packed, r_len_bad],
                            );
                            let r_handle = builder.inst_results(r_call)[0];
                            super::ops::check_ctx_fault(&mut builder, ctx_ptr, op_fault_block);
                            let (packed, len_and_bad) = pack_pending_bytes(&mut builder, &pb.bytes);
                            let call = helpers.call_binary_from_u64_concat(&mut builder,
                                &[ctx_ptr, packed, len_and_bad, r_handle],
                            );
                            let new_handle = builder.inst_results(call)[0];
                            super::ops::check_ctx_fault(&mut builder, ctx_ptr, op_fault_block);
                            regs[dest.0] = vec![new_handle];
                        }
                    } else {
                        let pb = pending_bin.take().unwrap();
                        let (packed, len_and_bad) = pack_pending_bytes(&mut builder, &pb.bytes);
                        let call = helpers.call_binary_from_u64_concat(&mut builder,
                            &[ctx_ptr, packed, len_and_bad, regs[right.0][0]],
                        );
                        let new_handle = builder.inst_results(call)[0];
                        super::ops::check_ctx_fault(&mut builder, ctx_ptr, op_fault_block);
                        regs[dest.0] = vec![new_handle];
                    }
                }

                Op::VecNew { dest, .. } if resets.get(dest).is_some_and(|src| !regs[src.0].is_empty()) => {
                    let old = regs[resets[dest].0][0];
                    let yes = builder.ins().iconst(types::I8, 1);
                    helpers.call_vec_clear(&mut builder, &[ctx_ptr, old, yes, yes]);
                    super::ops::check_ctx_fault(&mut builder, ctx_ptr, op_fault_block);
                    regs[dest.0] = vec![old];
                }
                Op::VecNew { dest, capacity } if local_scratch_vec.as_ref().is_some_and(|sv| sv.0 == b_idx && sv.1 == op_idx) => {
                    let (_, _, elem_slots, max_len, sv_handle, sv_ptr, sv_len, sv_cap, _) = local_scratch_vec.as_ref().unwrap();
                    let ptr_ty = builder.func.dfg.value_type(ctx_ptr);
                    let cached_h = builder.ins().load(types::I64, MemFlags::trusted(), ctx_ptr, OFF_SCRATCH_VEC_HANDLE);
                    let cached_s = builder.ins().uload32(MemFlags::trusted(), ctx_ptr, OFF_SCRATCH_VEC_SLOTS);
                    let has_h = builder.ins().icmp_imm(IntCC::NotEqual, cached_h, -1);
                    let match_s = builder.ins().icmp_imm(IntCC::Equal, cached_s, i64::from(*elem_slots));
                    let can_reuse = builder.ins().band(has_h, match_s);
                    let reuse_blk = builder.create_block();
                    let alloc_blk = builder.create_block();
                    builder.set_cold_block(alloc_blk);
                    let done_blk = builder.create_block();
                    builder.append_block_param(done_blk, types::I64);
                    builder.ins().brif(can_reuse, reuse_blk, &[], alloc_blk, &[]);
                    builder.switch_to_block(reuse_blk);
                    let sentinel = builder.ins().iconst(types::I64, -1);
                    builder.ins().store(MemFlags::trusted(), sentinel, ctx_ptr, OFF_SCRATCH_VEC_HANDLE);
                    builder.ins().jump(done_blk, &[cached_h]);
                    builder.switch_to_block(alloc_blk);
                    let is_signed = i64::from(matches!(func.kinds[capacity.0], ValueShape::I64));
                    let slots_val = builder.ins().iconst(types::I32, i64::from(*elem_slots));
                    let max_val = builder.ins().iconst(types::I64, *max_len);
                    let s_flag = builder.ins().iconst(types::I8, is_signed);
                    let shape_val = builder.ins().iconst(types::I32, i64::from(u32::MAX));
                    let call = helpers.call_vec_new(&mut builder,
                        &[ctx_ptr, slots_val, max_val, regs[capacity.0][0], s_flag, shape_val],
                    );
                    let new_h = builder.inst_results(call)[0];
                    super::ops::check_ctx_fault(&mut builder, ctx_ptr, op_fault_block);
                    builder.ins().jump(done_blk, &[new_h]);
                    builder.switch_to_block(done_blk);
                    let h = builder.block_params(done_blk)[0];
                    let hdrs = builder.ins().load(ptr_ty, MemFlags::trusted(), ctx_ptr, super::OFF_VEC_HEADERS_PTR);
                    let hdr_off = builder.ins().ishl_imm(h, 4);
                    let hdr = builder.ins().iadd(hdrs, hdr_off);
                    let data_p = builder.ins().load(ptr_ty, MemFlags::trusted(), hdr, 0);
                    let zero = builder.ins().iconst(types::I64, 0);
                    builder.ins().istore32(MemFlags::trusted(), zero, hdr, 8);
                    let vdirty_s1 = builder.ins().iconst(types::I8, 1);
                    builder.ins().store(MemFlags::trusted(), vdirty_s1, ctx_ptr, super::OFF_VECS_LEN_DIRTY);
                    let cap_v = builder.ins().uload32(MemFlags::trusted(), hdr, 12);
                    builder.ins().stack_store(h, *sv_handle, 0);
                    builder.def_var(*sv_ptr, data_p);
                    builder.def_var(*sv_len, zero);
                    builder.def_var(*sv_cap, cap_v);
                    regs[dest.0] = vec![h];
                }
                Op::VecNew { dest, capacity } if extra_cached_vecs.iter().any(|sv| sv.0 == b_idx && sv.1 == op_idx) => {
                    let (sv_idx, (_, _, elem_slots, max_len, sv_handle, sv_ptr, sv_len, sv_cap, _)) =
                        extra_cached_vecs.iter().enumerate().find(|(_, sv)| sv.0 == b_idx && sv.1 == op_idx).unwrap();
                    let ptr_ty = builder.func.dfg.value_type(ctx_ptr);
                    let use_scratch2 = sv_idx == 0 && const_ints[capacity.0] == Some(0);
                    let h = if use_scratch2 {
                        let cached_h = builder.ins().load(types::I64, MemFlags::trusted(), ctx_ptr, OFF_SCRATCH_VEC_HANDLE2);
                        let cached_s = builder.ins().uload32(MemFlags::trusted(), ctx_ptr, OFF_SCRATCH_VEC_SLOTS2);
                        let has_h = builder.ins().icmp_imm(IntCC::NotEqual, cached_h, -1);
                        let match_s = builder.ins().icmp_imm(IntCC::Equal, cached_s, i64::from(*elem_slots));
                        let can_reuse = builder.ins().band(has_h, match_s);
                        let reuse_blk = builder.create_block();
                        let alloc_blk = builder.create_block();
                        builder.set_cold_block(alloc_blk);
                        let done_blk = builder.create_block();
                        builder.append_block_param(done_blk, types::I64);
                        builder.ins().brif(can_reuse, reuse_blk, &[], alloc_blk, &[]);
                        builder.switch_to_block(reuse_blk);
                        let sentinel = builder.ins().iconst(types::I64, -1);
                        builder.ins().store(MemFlags::trusted(), sentinel, ctx_ptr, OFF_SCRATCH_VEC_HANDLE2);
                        builder.ins().jump(done_blk, &[cached_h]);
                        builder.switch_to_block(alloc_blk);
                        let is_signed = i64::from(matches!(func.kinds[capacity.0], ValueShape::I64));
                        let slots_val = builder.ins().iconst(types::I32, i64::from(*elem_slots));
                        let max_val = builder.ins().iconst(types::I64, *max_len);
                        let s_flag = builder.ins().iconst(types::I8, is_signed);
                        let shape_val = builder.ins().iconst(types::I32, i64::from(u32::MAX));
                        let call = helpers.call_vec_new(
                            &mut builder,
                            &[ctx_ptr, slots_val, max_val, regs[capacity.0][0], s_flag, shape_val],
                        );
                        let new_h = builder.inst_results(call)[0];
                        super::ops::check_ctx_fault(&mut builder, ctx_ptr, op_fault_block);
                        builder.ins().jump(done_blk, &[new_h]);
                        builder.switch_to_block(done_blk);
                        builder.block_params(done_blk)[0]
                    } else {
                        let is_signed = i64::from(matches!(func.kinds[capacity.0], ValueShape::I64));
                        let slots_val = builder.ins().iconst(types::I32, i64::from(*elem_slots));
                        let max_val = builder.ins().iconst(types::I64, *max_len);
                        let s_flag = builder.ins().iconst(types::I8, is_signed);
                        let shape_val = builder.ins().iconst(types::I32, i64::from(u32::MAX));
                        let call = helpers.call_vec_new(
                            &mut builder,
                            &[ctx_ptr, slots_val, max_val, regs[capacity.0][0], s_flag, shape_val],
                        );
                        let new_h = builder.inst_results(call)[0];
                        super::ops::check_ctx_fault(&mut builder, ctx_ptr, op_fault_block);
                        new_h
                    };
                    let hdrs = builder.ins().load(ptr_ty, MemFlags::trusted(), ctx_ptr, super::OFF_VEC_HEADERS_PTR);
                    let hdr_off = builder.ins().ishl_imm(h, 4);
                    let hdr = builder.ins().iadd(hdrs, hdr_off);
                    let data_p = builder.ins().load(ptr_ty, MemFlags::trusted(), hdr, 0);
                    let zero = builder.ins().iconst(types::I64, 0);
                    let vdirty_s2 = builder.ins().iconst(types::I8, 1);
                    builder.ins().store(MemFlags::trusted(), vdirty_s2, ctx_ptr, super::OFF_VECS_LEN_DIRTY);
                    if use_scratch2 {
                        builder.ins().istore32(MemFlags::trusted(), zero, hdr, 8);
                    }
                    let cap_v = builder.ins().uload32(MemFlags::trusted(), hdr, 12);
                    builder.ins().stack_store(h, *sv_handle, 0);
                    builder.def_var(*sv_ptr, data_p);
                    builder.def_var(*sv_len, zero);
                    builder.def_var(*sv_cap, cap_v);
                    regs[dest.0] = vec![h];
                }
                Op::Call { name, args, .. } | Op::CallUnit { name, args } if super::host_call::recognizes(name) => {
                    let dest = match op { Op::Call { dest, .. } => Some(*dest), _ => None };
                    if let Some(dop) = super::host_call::direct_table_op(name) {
                        use super::host_call::DirectTableOp;
                        let ptr_ty = builder.func.dfg.value_type(ctx_ptr);
                        if matches!(
                            dop,
                            DirectTableOp::AtomicLoadU64
                                | DirectTableOp::AtomicStoreU64
                                | DirectTableOp::AtomicFetchAddU64
                                | DirectTableOp::AtomicArrayLoadU64
                                | DirectTableOp::AtomicArrayStoreU64
                                | DirectTableOp::AtomicArrayFetchAddU64
                        ) {
                            if let Some(st) = jit_stats.as_mut() { st.atomic_inlined += 1; }
                            let is_array = matches!(
                                dop,
                                DirectTableOp::AtomicArrayLoadU64
                                    | DirectTableOp::AtomicArrayStoreU64
                                    | DirectTableOp::AtomicArrayFetchAddU64
                            );
                            let id = regs[args[0].0][0];
                            let idx_val = if is_array {
                                regs[args[1].0][0]
                            } else {
                                builder.ins().iconst(types::I64, 0)
                            };
                            let arg_val = match dop {
                                DirectTableOp::AtomicLoadU64 | DirectTableOp::AtomicArrayLoadU64 => {
                                    builder.ins().iconst(types::I64, 0)
                                }
                                DirectTableOp::AtomicStoreU64 | DirectTableOp::AtomicFetchAddU64 => {
                                    regs[args[1].0][0]
                                }
                                DirectTableOp::AtomicArrayStoreU64
                                | DirectTableOp::AtomicArrayFetchAddU64 => regs[args[2].0][0],
                                _ => unreachable!(),
                            };
                            let op_code: i64 = match dop {
                                DirectTableOp::AtomicLoadU64 | DirectTableOp::AtomicArrayLoadU64 => 0,
                                DirectTableOp::AtomicStoreU64 | DirectTableOp::AtomicArrayStoreU64 => 1,
                                DirectTableOp::AtomicFetchAddU64
                                | DirectTableOp::AtomicArrayFetchAddU64 => 2,
                                _ => unreachable!(),
                            };
                            let cache_base = builder.ins().load(ptr_ty, MemFlags::trusted(), ctx_ptr, super::OFF_ATOMIC_CACHE_PTR);
                            let cache_mask = builder.ins().load(types::I64, MemFlags::trusted(), ctx_ptr, super::OFF_ATOMIC_CACHE_MASK);
                            let slot_idx = builder.ins().band(id, cache_mask);
                            let slot_off = builder.ins().ishl_imm(slot_idx, 5);
                            let slot_ptr = builder.ins().iadd(cache_base, slot_off);
                            let cached_id = builder.ins().load(types::I64, MemFlags::trusted(), slot_ptr, 0);
                            let has_id = builder.ins().icmp_imm(IntCC::NotEqual, id, 0);
                            let id_eq = builder.ins().icmp(IntCC::Equal, cached_id, id);
                            let fast_ok = builder.ins().band(has_id, id_eq);
                            let check_slot_blk = builder.create_block();
                            let fast_op_blk = builder.create_block();
                            let slow_blk = builder.create_block();
                            builder.set_cold_block(slow_blk);
                            let slow_ok_blk = builder.create_block();
                            let done_blk = builder.create_block();
                            builder.append_block_param(done_blk, types::I8);
                            builder.append_block_param(done_blk, types::I64);
                            builder.ins().brif(fast_ok, check_slot_blk, &[], slow_blk, &[]);

                            builder.switch_to_block(check_slot_blk);
                            let closed_ptr = builder.ins().load(ptr_ty, MemFlags::trusted(), slot_ptr, 8);
                            let closed = builder.ins().load(types::I8, MemFlags::trusted(), closed_ptr, 0);
                            if !cfg!(target_arch = "x86_64") {
                                builder.ins().fence();
                            }
                            let is_open = builder.ins().icmp_imm(IntCC::Equal, closed, 0);
                            let cached_len = builder.ins().load(types::I64, MemFlags::trusted(), slot_ptr, 24);
                            let shape_ok = if is_array {
                                builder.ins().icmp(IntCC::UnsignedLessThan, idx_val, cached_len)
                            } else {
                                builder.ins().icmp_imm(IntCC::Equal, cached_len, 0)
                            };
                            let open_and_valid = builder.ins().band(is_open, shape_ok);
                            builder.ins().brif(open_and_valid, fast_op_blk, &[], slow_blk, &[]);

                            builder.switch_to_block(fast_op_blk);
                            let base_addr = builder.ins().load(ptr_ty, MemFlags::trusted(), slot_ptr, 16);
                            let val_addr = if is_array {
                                let elem_off = builder.ins().ishl_imm(idx_val, 3);
                                builder.ins().iadd(base_addr, elem_off)
                            } else {
                                base_addr
                            };
                            let zero_tag = builder.ins().iconst(types::I8, 0);
                            match op_code {
                                0 => {
                                    if !cfg!(target_arch = "x86_64") {
                                        builder.ins().fence();
                                    }
                                    let loaded = builder.ins().load(types::I64, MemFlags::trusted(), val_addr, 0);
                                    if !cfg!(target_arch = "x86_64") {
                                        builder.ins().fence();
                                    }
                                    builder.ins().jump(done_blk, &[zero_tag, loaded]);
                                }
                                1 => {
                                    let _ = builder.ins().atomic_rmw(
                                        types::I64,
                                        MemFlags::trusted(),
                                        cranelift_codegen::ir::AtomicRmwOp::Xchg,
                                        val_addr,
                                        arg_val,
                                    );
                                    let one = builder.ins().iconst(types::I64, 1);
                                    builder.ins().jump(done_blk, &[zero_tag, one]);
                                }
                                2 => {
                                    let cas_loop = builder.create_block();
                                    let cas_try = builder.create_block();
                                    builder.append_block_param(cas_loop, types::I64);
                                    let init_old = builder.ins().load(types::I64, MemFlags::trusted(), val_addr, 0);
                                    builder.ins().jump(cas_loop, &[init_old]);

                                    builder.switch_to_block(cas_loop);
                                    let old = builder.block_params(cas_loop)[0];
                                    let (sum, ovf) = builder.ins().uadd_overflow(old, arg_val);
                                    builder.ins().brif(ovf, slow_blk, &[], cas_try, &[]);

                                    builder.switch_to_block(cas_try);
                                    let got = builder.ins().atomic_cas(MemFlags::trusted(), val_addr, old, sum);
                                    let ok = builder.ins().icmp(IntCC::Equal, got, old);
                                    builder.ins().brif(ok, done_blk, &[zero_tag, old], cas_loop, &[got]);
                                }
                                _ => unreachable!(),
                            }

                            builder.switch_to_block(slow_blk);
                            let op_c = builder.ins().iconst(types::I8, op_code);
                            let call = if is_array {
                                helpers.call_atomic_array_u64(&mut builder, &[ctx_ptr, op_c, id, idx_val, arg_val])
                            } else {
                                helpers.call_atomic_u64(&mut builder, &[ctx_ptr, op_c, id, arg_val])
                            };
                            let status = builder.inst_results(call)[0];
                            builder.ins().brif(status, op_fault_block, &[status], slow_ok_blk, &[]);

                            builder.switch_to_block(slow_ok_blk);
                            let raw_tag = load_slot(&mut builder, ctx_ptr, OFF_RET_SLOTS, 0);
                            let slow_tag = builder.ins().ireduce(types::I8, raw_tag);
                            let slow_val = load_slot(&mut builder, ctx_ptr, OFF_RET_SLOTS, 8);
                            builder.ins().jump(done_blk, &[slow_tag, slow_val]);

                            builder.switch_to_block(done_blk);
                            let cur_f = fuel.get(&mut builder);
                            let next_f = builder.ins().iadd_imm(cur_f, -1);
                            fuel.set(&mut builder, next_f);
                            if let Some(dest) = dest {
                                let layout = ShapeLayout::of(&func.kinds[dest.0]).ok_or("unsupported host result")?;
                                let d_tag = builder.block_params(done_blk)[0];
                                let d_val = builder.block_params(done_blk)[1];
                                regs[dest.0] = layout.slots.into_iter().enumerate().map(|(i, ty)| {
                                    if i == 0 {
                                        if ty == types::I8 { d_tag } else { builder.ins().uextend(ty, d_tag) }
                                    } else if i == 1 {
                                        unpack_slot_from_i64(&mut builder, d_val, ty)
                                    } else {
                                        builder.ins().iconst(ty, 0)
                                    }
                                }).collect();
                            }
                            continue;
                        }
                        // Inline single-array linear-probing Cranelift fast paths for PdictGet (fused u64),
                        // PdictPut (discard, 8B->8B), and PdictErase (discard, 8B) via direct JitContext slots/mask.
                        if dop == DirectTableOp::PdictGet {
                            if let Some((dest_r, &(bin_r, little))) = dest.and_then(|d| fused_get_map.get(&d.0).map(|v| (d, v))) {
                                if let Some(st) = jit_stats.as_mut() {
                                    st.host_direct += 1;
                                    st.host_fused_u64 += 1;
                                    if ephemeral_pack_u64.contains_key(&args[0].0) {
                                        st.host_ephemeral_pack += 1;
                                    }
                                }

                                let mask = builder.ins().load(types::I64, MemFlags::trusted(), ctx_ptr, super::OFF_CTX_PDICT_MASK);
                                let has_mask = builder.ins().icmp_imm(IntCC::NotEqual, mask, 0);

                                let probe_blk = builder.create_block();
                                builder.append_block_param(probe_blk, types::I64);
                                builder.append_block_param(probe_blk, types::I64);
                                let init_probe_blk = builder.create_block();
                                let hit01_blk = builder.create_block();
                                builder.append_block_param(hit01_blk, ptr_ty);
                                let hit_blk = builder.create_block();
                                builder.append_block_param(hit_blk, types::I64);
                                let after_01_blk = builder.create_block();
                                let loop_blk = builder.create_block();
                                builder.append_block_param(loop_blk, types::I64);
                                let other_k_blk = builder.create_block();
                                let step_blk = builder.create_block();
                                let miss_blk = builder.create_block();
                                let ret_none_blk = builder.create_block();
                                let slow_blk = builder.create_block();
                                builder.set_cold_block(slow_blk);
                                let slow_fault_blk = builder.create_block();
                                builder.set_cold_block(slow_fault_blk);
                                builder.append_block_param(slow_fault_blk, types::I8);
                                let slow_ok_blk = builder.create_block();
                                let done_blk = builder.create_block();
                                builder.append_block_param(done_blk, types::I64);
                                builder.append_block_param(done_blk, types::I64);
                                builder.append_block_param(done_blk, types::I64);
                                builder.append_block_param(done_blk, types::I64);

                                let ephem_pair = try_emit_ephemeral_u64_pair(&mut builder, args[0], &regs, &const_ints, &ephemeral_pack_u64);
                                let slice_args = if let Some((k_ne, k_sw)) = ephem_pair {
                                    builder.ins().brif(has_mask, probe_blk, &[k_ne, k_sw], slow_blk, &[]);
                                    None
                                } else {
                                    let (kp, kl) = emit_binary_slice_args(&mut builder, args[0], ephemeral_bin_slot0, 0, &regs, &const_ints, &ephemeral_pack_u64, &ephemeral_blobs, &mut helpers, ctx_ptr, ptr_ty);
                                    let is_len8 = builder.ins().icmp_imm(IntCC::Equal, kl, 8);
                                    let can_load_k = builder.ins().band(has_mask, is_len8);
                                    let load_k_blk = builder.create_block();
                                    builder.ins().brif(can_load_k, load_k_blk, &[], slow_blk, &[]);
                                    builder.switch_to_block(load_k_blk);
                                    let loaded_k = builder.ins().load(types::I64, MemFlags::new().with_notrap(), kp, 0);
                                    let loaded_sw = builder.ins().bswap(loaded_k);
                                    builder.ins().jump(probe_blk, &[loaded_k, loaded_sw]);
                                    Some((kp, kl))
                                };

                                builder.switch_to_block(probe_blk);
                                let k_ne = builder.block_params(probe_blk)[0];
                                let k_sw = builder.block_params(probe_blk)[1];
                                let norm_k = builder.ins().icmp_imm(IntCC::UnsignedGreaterThanOrEqual, k_ne, 2);
                                builder.ins().brif(norm_k, init_probe_blk, &[], slow_blk, &[]);

                                builder.switch_to_block(init_probe_blk);
                                let slots = builder.ins().load(ptr_ty, MemFlags::trusted(), ctx_ptr, super::OFF_CTX_PDICT_SLOTS_PTR);
                                let hash = emit_pdict_hash_u64_swapped(&mut builder, k_ne, Some(k_sw));
                                let idx0 = builder.ins().band(hash, mask);
                                let idx0_ptr = if ptr_ty == types::I64 { idx0 } else { builder.ins().ireduce(ptr_ty, idx0) };
                                let off0 = builder.ins().ishl_imm(idx0_ptr, 4);
                                let slot0 = builder.ins().iadd(slots, off0);
                                let ek0 = builder.ins().load(types::I64, MemFlags::trusted(), slot0, 0);

                                // Partner slot `idx0 ^ 1` is guaranteed inside the exact same 32-byte half-cache-line!
                                let idx1 = builder.ins().bxor_imm(idx0, 1);
                                let idx1_ptr = if ptr_ty == types::I64 { idx1 } else { builder.ins().ireduce(ptr_ty, idx1) };
                                let off1 = builder.ins().ishl_imm(idx1_ptr, 4);
                                let slot1 = builder.ins().iadd(slots, off1);
                                let ek1 = builder.ins().load(types::I64, MemFlags::trusted(), slot1, 0);

                                let eq0 = builder.ins().icmp(IntCC::Equal, ek0, k_ne);
                                let eq1 = builder.ins().icmp(IntCC::Equal, ek1, k_ne);
                                let hit01 = builder.ins().bor(eq0, eq1);
                                let hit_slot = builder.ins().select(eq0, slot0, slot1);
                                builder.ins().brif(hit01, hit01_blk, &[hit_slot], after_01_blk, &[]);

                                builder.switch_to_block(hit01_blk);
                                let hs = builder.block_params(hit01_blk)[0];
                                let ev01 = builder.ins().load(types::I64, MemFlags::trusted(), hs, 8);
                                builder.ins().jump(hit_blk, &[ev01]);

                                builder.switch_to_block(after_01_blk);
                                let z0 = builder.ins().icmp_imm(IntCC::Equal, ek0, 0);
                                let z1 = builder.ins().icmp_imm(IntCC::Equal, ek1, 0);
                                let any_z = builder.ins().bor(z0, z1);
                                let idx0_or1 = builder.ins().bor_imm(idx0, 1);
                                let idx2_raw = builder.ins().iadd_imm(idx0_or1, 1);
                                let idx2 = builder.ins().band(idx2_raw, mask);
                                builder.ins().brif(any_z, miss_blk, &[], loop_blk, &[idx2]);

                                builder.switch_to_block(loop_blk);
                                let idx64 = builder.block_params(loop_blk)[0];
                                let idx_ptr = if ptr_ty == types::I64 { idx64 } else { builder.ins().ireduce(ptr_ty, idx64) };
                                let slot_off = builder.ins().ishl_imm(idx_ptr, 4);
                                let slot_addr = builder.ins().iadd(slots, slot_off);
                                let ek = builder.ins().load(types::I64, MemFlags::trusted(), slot_addr, 0);
                                let k_eq = builder.ins().icmp(IntCC::Equal, ek, k_ne);
                                builder.ins().brif(k_eq, hit01_blk, &[slot_addr], other_k_blk, &[]);

                                builder.switch_to_block(other_k_blk);
                                let is_zero = builder.ins().icmp_imm(IntCC::Equal, ek, 0);
                                builder.ins().brif(is_zero, miss_blk, &[], step_blk, &[]);

                                builder.switch_to_block(step_blk);
                                let idx_next_raw = builder.ins().iadd_imm(idx64, 1);
                                let idx_next = builder.ins().band(idx_next_raw, mask);
                                builder.ins().jump(loop_blk, &[idx_next]);

                                builder.switch_to_block(miss_blk);
                                let hdr_m = builder.ins().load(ptr_ty, MemFlags::trusted(), ctx_ptr, super::OFF_PDICT_FAST_PTR);
                                let gen_len = builder.ins().load(types::I64, MemFlags::trusted(), hdr_m, crate::process_dict::OFF_PDICT_GEN_LEN);
                                let has_gen = builder.ins().icmp_imm(IntCC::NotEqual, gen_len, 0);
                                builder.ins().brif(has_gen, slow_blk, &[], ret_none_blk, &[]);

                                builder.switch_to_block(ret_none_blk);
                                let z_none = builder.ins().iconst(types::I64, 0);
                                let neg1_none = builder.ins().iconst(types::I64, -1);
                                builder.ins().jump(done_blk, &[z_none, neg1_none, z_none, z_none]);

                                builder.switch_to_block(hit_blk);
                                let ev = builder.block_params(hit_blk)[0];
                                let unpacked = if (little != 0) == cfg!(target_endian = "little") {
                                    ev
                                } else {
                                    builder.ins().bswap(ev)
                                };
                                let c0 = builder.ins().iconst(types::I64, 0);
                                let c8 = builder.ins().iconst(types::I64, 8);
                                builder.ins().jump(done_blk, &[c0, c0, unpacked, c8]);

                                builder.switch_to_block(slow_blk);
                                let lflag = builder.ins().iconst(types::I8, i64::from(little));
                                let call = if let Some((k_reg, _)) = ephem_pair {
                                    helpers.call_pdict_get_k8_u64(&mut builder, &[ctx_ptr, k_reg, lflag])
                                } else {
                                    let (kp, kl) = slice_args.unwrap();
                                    helpers.call_pdict_get_u64_bytes(&mut builder, &[ctx_ptr, kp, kl, lflag])
                                };
                                let status = builder.inst_results(call)[0];
                                builder.ins().brif(status, slow_fault_blk, &[status], slow_ok_blk, &[]);

                                builder.switch_to_block(slow_fault_blk);
                                let f_st = builder.block_params(slow_fault_blk)[0];
                                let cf_err = fuel.get(&mut builder);
                                let nf_err = builder.ins().iadd_imm(cf_err, -2);
                                fuel.set(&mut builder, nf_err);
                                builder.ins().jump(op_fault_block, &[f_st]);

                                builder.switch_to_block(slow_ok_blk);
                                let ret_base = slot_base(&mut builder, ctx_ptr, OFF_RET_SLOTS);
                                let s0 = builder.ins().load(types::I64, MemFlags::trusted(), ret_base, 0);
                                let s1 = builder.ins().load(types::I64, MemFlags::trusted(), ret_base, 8);
                                let s2 = builder.ins().load(types::I64, MemFlags::trusted(), ret_base, 16);
                                let s3 = builder.ins().load(types::I64, MemFlags::trusted(), ret_base, 24);
                                builder.ins().jump(done_blk, &[s0, s1, s2, s3]);

                                builder.switch_to_block(done_blk);
                                let cur_f = fuel.get(&mut builder);
                                let next_f = builder.ins().iadd_imm(cur_f, -2);
                                fuel.set(&mut builder, next_f);
                                let d_params = builder.block_params(done_blk).to_vec();
                                fused_get_unpacked_val.insert(bin_r, d_params[2]);
                                fused_get_actual_len.insert(bin_r, d_params[3]);
                                let layout = ShapeLayout::of(&func.kinds[dest_r.0]).ok_or("unsupported host result")?;
                                regs[dest_r.0] = layout.slots.into_iter().enumerate().map(|(i, ty)| {
                                    unpack_slot_from_i64(&mut builder, d_params[i], ty)
                                }).collect();
                                continue;
                            }
                        }

                        if dop == DirectTableOp::PdictPut
                            && dest.is_none_or(|d| matches!(func.kinds[d.0], ValueShape::Result(..)) && dead_ok_results[d.0])
                            && ephemeral_pack_u64.contains_key(&args[0].0)
                            && ephemeral_pack_u64.contains_key(&args[1].0)
                        {
                            if let Some(st) = jit_stats.as_mut() {
                                st.host_direct += 1;
                                st.host_ephemeral_pack += 1;
                                st.host_discard_ok += 1;
                            }

                            let (k_ne, k_sw) = try_emit_ephemeral_u64_pair(&mut builder, args[0], &regs, &const_ints, &ephemeral_pack_u64).unwrap();
                            let v_ne = try_emit_ephemeral_u64_ne(&mut builder, args[1], &regs, &const_ints, &ephemeral_pack_u64).unwrap();
                            let mask = builder.ins().load(types::I64, MemFlags::trusted(), ctx_ptr, super::OFF_CTX_PDICT_MASK);
                            let has_mask = builder.ins().icmp_imm(IntCC::NotEqual, mask, 0);
                            let norm_k = builder.ins().icmp_imm(IntCC::UnsignedGreaterThanOrEqual, k_ne, 2);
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
                            let hdr = builder.ins().load(ptr_ty, MemFlags::trusted(), ctx_ptr, super::OFF_PDICT_FAST_PTR);
                            let slots = builder.ins().load(ptr_ty, MemFlags::trusted(), ctx_ptr, super::OFF_CTX_PDICT_SLOTS_PTR);
                            let gen_len = builder.ins().load(types::I64, MemFlags::trusted(), hdr, crate::process_dict::OFF_PDICT_GEN_LEN);
                            let no_gen = builder.ins().icmp_imm(IntCC::Equal, gen_len, 0);
                            builder.ins().brif(no_gen, init_probe_blk, &[], slow_blk, &[]);

                            builder.switch_to_block(init_probe_blk);
                            let hash = emit_pdict_hash_u64_swapped(&mut builder, k_ne, Some(k_sw));
                            let idx0 = builder.ins().band(hash, mask);
                            let idx0_ptr = if ptr_ty == types::I64 { idx0 } else { builder.ins().ireduce(ptr_ty, idx0) };
                            let off0 = builder.ins().ishl_imm(idx0_ptr, 4);
                            let slot0 = builder.ins().iadd(slots, off0);
                            let ek0 = builder.ins().load(types::I64, MemFlags::trusted(), slot0, 0);

                            let idx1 = builder.ins().bxor_imm(idx0, 1);
                            let idx1_ptr = if ptr_ty == types::I64 { idx1 } else { builder.ins().ireduce(ptr_ty, idx1) };
                            let off1 = builder.ins().ishl_imm(idx1_ptr, 4);
                            let slot1 = builder.ins().iadd(slots, off1);
                            let ek1 = builder.ins().load(types::I64, MemFlags::trusted(), slot1, 0);

                            let eq0 = builder.ins().icmp(IntCC::Equal, ek0, k_ne);
                            let eq1 = builder.ins().icmp(IntCC::Equal, ek1, k_ne);
                            let hit01 = builder.ins().bor(eq0, eq1);
                            let ow_slot = builder.ins().select(eq0, slot0, slot1);
                            builder.ins().brif(hit01, ow_blk, &[ow_slot], check_01_ins_blk, &[]);

                            builder.switch_to_block(ow_blk);
                            let target_ow = builder.block_params(ow_blk)[0];
                            builder.ins().store(MemFlags::trusted(), v_ne, target_ow, 8);
                            let z0 = builder.ins().iconst(types::I64, 0);
                            let neg1_0 = builder.ins().iconst(types::I64, -1);
                            builder.ins().jump(done_blk, &[z0, neg1_0]);

                            builder.switch_to_block(check_01_ins_blk);
                            let emp0 = builder.ins().icmp_imm(IntCC::Equal, ek0, 0);
                            builder.ins().brif(emp0, try_emp0_blk, &[], try_emp1_blk, &[]);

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
                            builder.ins().brif(emp1, check_ins_blk, &[slot1, saw0], loop_blk, &[idx2, saw01]);

                            builder.switch_to_block(loop_blk);
                            let idx64 = builder.block_params(loop_blk)[0];
                            let saw_tomb = builder.block_params(loop_blk)[1];
                            let idx_ptr = if ptr_ty == types::I64 { idx64 } else { builder.ins().ireduce(ptr_ty, idx64) };
                            let slot_off = builder.ins().ishl_imm(idx_ptr, 4);
                            let slot_addr = builder.ins().iadd(slots, slot_off);
                            let ek = builder.ins().load(types::I64, MemFlags::trusted(), slot_addr, 0);
                            let k_eq = builder.ins().icmp(IntCC::Equal, ek, k_ne);
                            builder.ins().brif(k_eq, ow_blk, &[slot_addr], other_k_blk, &[]);

                            builder.switch_to_block(other_k_blk);
                            let is_emp = builder.ins().icmp_imm(IntCC::Equal, ek, 0);
                            builder.ins().brif(is_emp, check_ins_blk, &[slot_addr, saw_tomb], step_other_blk, &[]);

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
                            let used = builder.ins().load(types::I64, MemFlags::trusted(), hdr, crate::process_dict::OFF_PDICT_USED);
                            let used2 = builder.ins().ishl_imm(used, 1);
                            let under_half = builder.ins().icmp(IntCC::UnsignedLessThan, used2, mask);
                            let can_ins = builder.ins().band(no_tomb, under_half);
                            builder.ins().brif(can_ins, ins_blk, &[cand_slot], slow_blk, &[]);

                            builder.switch_to_block(ins_blk);
                            let ins_slot = builder.block_params(ins_blk)[0];
                            builder.ins().store(MemFlags::trusted(), k_ne, ins_slot, 0);
                            builder.ins().store(MemFlags::trusted(), v_ne, ins_slot, 8);
                            let cur_len = builder.ins().load(types::I64, MemFlags::trusted(), hdr, crate::process_dict::OFF_PDICT_LEN);
                            let next_len = builder.ins().iadd_imm(cur_len, 1);
                            builder.ins().store(MemFlags::trusted(), next_len, hdr, crate::process_dict::OFF_PDICT_LEN);
                            let next_used = builder.ins().iadd_imm(used, 1);
                            builder.ins().store(MemFlags::trusted(), next_used, hdr, crate::process_dict::OFF_PDICT_USED);
                            let cur_bytes = builder.ins().load(ptr_ty, MemFlags::trusted(), hdr, crate::process_dict::OFF_PDICT_BYTES);
                            let next_bytes = builder.ins().iadd_imm(cur_bytes, 16);
                            builder.ins().store(MemFlags::trusted(), next_bytes, hdr, crate::process_dict::OFF_PDICT_BYTES);
                            let z1 = builder.ins().iconst(types::I64, 0);
                            let neg1_1 = builder.ins().iconst(types::I64, -1);
                            builder.ins().jump(done_blk, &[z1, neg1_1]);

                            builder.switch_to_block(slow_blk);
                            let call = helpers.call_pdict_put_k8_v8_discard(&mut builder, &[ctx_ptr, k_ne, v_ne]);
                            let status = builder.inst_results(call)[0];
                            builder.ins().brif(status, slow_fault_blk, &[status], slow_ok_blk, &[]);

                            builder.switch_to_block(slow_fault_blk);
                            let f_st = builder.block_params(slow_fault_blk)[0];
                            let cf_err = fuel.get(&mut builder);
                            let nf_err = builder.ins().iadd_imm(cf_err, -2);
                            fuel.set(&mut builder, nf_err);
                            builder.ins().jump(op_fault_block, &[f_st]);

                            builder.switch_to_block(slow_ok_blk);
                            let ret_base = slot_base(&mut builder, ctx_ptr, OFF_RET_SLOTS);
                            let s0 = builder.ins().load(types::I64, MemFlags::trusted(), ret_base, 0);
                            let s1 = builder.ins().load(types::I64, MemFlags::trusted(), ret_base, 8);
                            builder.ins().jump(done_blk, &[s0, s1]);

                            builder.switch_to_block(done_blk);
                            let cur_f = fuel.get(&mut builder);
                            let next_f = builder.ins().iadd_imm(cur_f, -2);
                            fuel.set(&mut builder, next_f);
                            if let Some(dest_r) = dest {
                                let d_params = builder.block_params(done_blk).to_vec();
                                let layout = ShapeLayout::of(&func.kinds[dest_r.0]).ok_or("unsupported host result")?;
                                regs[dest_r.0] = layout.slots.into_iter().enumerate().map(|(i, ty)| {
                                    if i >= 2 {
                                        builder.ins().iconst(ty, 0)
                                    } else {
                                        unpack_slot_from_i64(&mut builder, d_params[i], ty)
                                    }
                                }).collect();
                            }
                            continue;
                        }

                        if dop == DirectTableOp::PdictErase
                            && dest.is_none_or(|d| matches!(func.kinds[d.0], ValueShape::Result(..)) && dead_ok_results[d.0])
                            && ephemeral_pack_u64.contains_key(&args[0].0)
                        {
                            if let Some(st) = jit_stats.as_mut() {
                                st.host_direct += 1;
                                st.host_ephemeral_pack += 1;
                                st.host_discard_ok += 1;
                            }

                            let (k_ne, k_sw) = try_emit_ephemeral_u64_pair(&mut builder, args[0], &regs, &const_ints, &ephemeral_pack_u64).unwrap();
                            let mask = builder.ins().load(types::I64, MemFlags::trusted(), ctx_ptr, super::OFF_CTX_PDICT_MASK);
                            let has_mask = builder.ins().icmp_imm(IntCC::NotEqual, mask, 0);
                            let norm_k = builder.ins().icmp_imm(IntCC::UnsignedGreaterThanOrEqual, k_ne, 2);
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
                            let hdr = builder.ins().load(ptr_ty, MemFlags::trusted(), ctx_ptr, super::OFF_PDICT_FAST_PTR);
                            let slots = builder.ins().load(ptr_ty, MemFlags::trusted(), ctx_ptr, super::OFF_CTX_PDICT_SLOTS_PTR);
                            let cur_len = builder.ins().load(types::I64, MemFlags::trusted(), hdr, crate::process_dict::OFF_PDICT_LEN);
                            let small_tbl = builder.ins().icmp_imm(IntCC::UnsignedLessThan, mask, 4095);
                            let four64 = builder.ins().iconst(types::I64, 4);
                            let mask_div64 = builder.ins().ushr_imm(mask, 6);
                            let min_big = builder.ins().iadd_imm(mask_div64, 5);
                            let min_len = builder.ins().select(small_tbl, four64, min_big);
                            let no_shrink = builder.ins().icmp(IntCC::UnsignedGreaterThanOrEqual, cur_len, min_len);
                            builder.ins().brif(no_shrink, init_probe_blk, &[], slow_blk, &[]);

                            builder.switch_to_block(init_probe_blk);
                            let hash = emit_pdict_hash_u64_swapped(&mut builder, k_ne, Some(k_sw));
                            let idx0 = builder.ins().band(hash, mask);
                            let idx0_ptr = if ptr_ty == types::I64 { idx0 } else { builder.ins().ireduce(ptr_ty, idx0) };
                            let off0 = builder.ins().ishl_imm(idx0_ptr, 4);
                            let slot0 = builder.ins().iadd(slots, off0);
                            let ek0 = builder.ins().load(types::I64, MemFlags::trusted(), slot0, 0);

                            let idx1 = builder.ins().bxor_imm(idx0, 1);
                            let idx1_ptr = if ptr_ty == types::I64 { idx1 } else { builder.ins().ireduce(ptr_ty, idx1) };
                            let off1 = builder.ins().ishl_imm(idx1_ptr, 4);
                            let slot1 = builder.ins().iadd(slots, off1);
                            let ek1 = builder.ins().load(types::I64, MemFlags::trusted(), slot1, 0);

                            let eq0 = builder.ins().icmp(IntCC::Equal, ek0, k_ne);
                            let eq1 = builder.ins().icmp(IntCC::Equal, ek1, k_ne);
                            let hit01 = builder.ins().bor(eq0, eq1);
                            let hit_idx = builder.ins().select(eq0, idx0, idx1);
                            let hit_slot = builder.ins().select(eq0, slot0, slot1);
                            builder.ins().brif(hit01, del_blk, &[hit_idx, hit_slot], after_01_blk, &[]);

                            builder.switch_to_block(after_01_blk);
                            let z0 = builder.ins().icmp_imm(IntCC::Equal, ek0, 0);
                            let z1 = builder.ins().icmp_imm(IntCC::Equal, ek1, 0);
                            let any_z = builder.ins().bor(z0, z1);
                            let idx0_or1 = builder.ins().bor_imm(idx0, 1);
                            let idx2_raw = builder.ins().iadd_imm(idx0_or1, 1);
                            let idx2 = builder.ins().band(idx2_raw, mask);
                            builder.ins().brif(any_z, miss_blk, &[], loop_blk, &[idx2]);

                            builder.switch_to_block(loop_blk);
                            let idx64 = builder.block_params(loop_blk)[0];
                            let idx_ptr = if ptr_ty == types::I64 { idx64 } else { builder.ins().ireduce(ptr_ty, idx64) };
                            let slot_off = builder.ins().ishl_imm(idx_ptr, 4);
                            let slot_addr = builder.ins().iadd(slots, slot_off);
                            let ek = builder.ins().load(types::I64, MemFlags::trusted(), slot_addr, 0);
                            let k_eq = builder.ins().icmp(IntCC::Equal, ek, k_ne);
                            builder.ins().brif(k_eq, del_blk, &[idx64, slot_addr], other_k_blk, &[]);

                            builder.switch_to_block(other_k_blk);
                            let is_zero = builder.ins().icmp_imm(IntCC::Equal, ek, 0);
                            builder.ins().brif(is_zero, miss_blk, &[], step_blk, &[]);

                            builder.switch_to_block(step_blk);
                            let n_raw = builder.ins().iadd_imm(idx64, 1);
                            let n_idx = builder.ins().band(n_raw, mask);
                            builder.ins().jump(loop_blk, &[n_idx]);

                            builder.switch_to_block(miss_blk);
                            let gen_len = builder.ins().load(types::I64, MemFlags::trusted(), hdr, crate::process_dict::OFF_PDICT_GEN_LEN);
                            let has_gen = builder.ins().icmp_imm(IntCC::NotEqual, gen_len, 0);
                            builder.ins().brif(has_gen, slow_blk, &[], noop_blk, &[]);

                            builder.switch_to_block(noop_blk);
                            let z_n = builder.ins().iconst(types::I64, 0);
                            let neg1_n = builder.ins().iconst(types::I64, -1);
                            builder.ins().jump(done_blk, &[z_n, neg1_n]);

                            builder.switch_to_block(del_blk);
                            let d_idx64 = builder.block_params(del_blk)[0];
                            let d_slot_addr = builder.block_params(del_blk)[1];
                            let p_idx64 = builder.ins().bxor_imm(d_idx64, 1);
                            let p_idx_ptr = if ptr_ty == types::I64 { p_idx64 } else { builder.ins().ireduce(ptr_ty, p_idx64) };
                            let p_slot_off = builder.ins().ishl_imm(p_idx_ptr, 4);
                            let p_slot_addr = builder.ins().iadd(slots, p_slot_off);
                            let p_ek = builder.ins().load(types::I64, MemFlags::trusted(), p_slot_addr, 0);
                            let p_emp = builder.ins().icmp_imm(IntCC::Equal, p_ek, 0);

                            let d_or1 = builder.ins().bor_imm(d_idx64, 1);
                            let np_raw = builder.ins().iadd_imm(d_or1, 1);
                            let np_idx64 = builder.ins().band(np_raw, mask);
                            let np_idx_ptr = if ptr_ty == types::I64 { np_idx64 } else { builder.ins().ireduce(ptr_ty, np_idx64) };
                            let np_slot_off = builder.ins().ishl_imm(np_idx_ptr, 4);
                            let np_slot_addr = builder.ins().iadd(slots, np_slot_off);
                            let np_ek = builder.ins().load(types::I64, MemFlags::trusted(), np_slot_addr, 0);
                            let np_emp = builder.ins().icmp_imm(IntCC::Equal, np_ek, 0);

                            let can_zero = builder.ins().band(p_emp, np_emp);
                            let z_st = builder.ins().iconst(types::I64, 0);
                            let o_st = builder.ins().iconst(types::I64, 1);
                            let new_ek = builder.ins().select(can_zero, z_st, o_st);
                            builder.ins().store(MemFlags::trusted(), new_ek, d_slot_addr, 0);
                            let used = builder.ins().load(types::I64, MemFlags::trusted(), hdr, crate::process_dict::OFF_PDICT_USED);
                            let used_dec = builder.ins().select(can_zero, o_st, z_st);
                            let next_used = builder.ins().isub(used, used_dec);
                            builder.ins().store(MemFlags::trusted(), next_used, hdr, crate::process_dict::OFF_PDICT_USED);
                            let next_len = builder.ins().iadd_imm(cur_len, -1);
                            builder.ins().store(MemFlags::trusted(), next_len, hdr, crate::process_dict::OFF_PDICT_LEN);
                            let cur_bytes = builder.ins().load(ptr_ty, MemFlags::trusted(), hdr, crate::process_dict::OFF_PDICT_BYTES);
                            let next_bytes = builder.ins().iadd_imm(cur_bytes, -16);
                            builder.ins().store(MemFlags::trusted(), next_bytes, hdr, crate::process_dict::OFF_PDICT_BYTES);
                            let neg1_d = builder.ins().iconst(types::I64, -1);
                            builder.ins().jump(done_blk, &[z_st, neg1_d]);

                            builder.switch_to_block(slow_blk);
                            let call = helpers.call_pdict_erase_k8_discard(&mut builder, &[ctx_ptr, k_ne]);
                            let status = builder.inst_results(call)[0];
                            builder.ins().brif(status, slow_fault_blk, &[status], slow_ok_blk, &[]);

                            builder.switch_to_block(slow_fault_blk);
                            let f_st = builder.block_params(slow_fault_blk)[0];
                            let cf_err = fuel.get(&mut builder);
                            let nf_err = builder.ins().iadd_imm(cf_err, -2);
                            fuel.set(&mut builder, nf_err);
                            builder.ins().jump(op_fault_block, &[f_st]);

                            builder.switch_to_block(slow_ok_blk);
                            let ret_base = slot_base(&mut builder, ctx_ptr, OFF_RET_SLOTS);
                            let s0 = builder.ins().load(types::I64, MemFlags::trusted(), ret_base, 0);
                            let s1 = builder.ins().load(types::I64, MemFlags::trusted(), ret_base, 8);
                            builder.ins().jump(done_blk, &[s0, s1]);

                            builder.switch_to_block(done_blk);
                            let cur_f = fuel.get(&mut builder);
                            let next_f = builder.ins().iadd_imm(cur_f, -2);
                            fuel.set(&mut builder, next_f);
                            if let Some(dest_r) = dest {
                                let d_params = builder.block_params(done_blk).to_vec();
                                let layout = ShapeLayout::of(&func.kinds[dest_r.0]).ok_or("unsupported host result")?;
                                regs[dest_r.0] = layout.slots.into_iter().enumerate().map(|(i, ty)| {
                                    if i >= 2 {
                                        builder.ins().iconst(ty, 0)
                                    } else {
                                        unpack_slot_from_i64(&mut builder, d_params[i], ty)
                                    }
                                }).collect();
                            }
                            continue;
                        }

                        if let Some(st) = jit_stats.as_mut() {
                            st.host_direct += 1;
                            if dest.and_then(|d| fused_get_map.get(&d.0)).is_some() {
                                st.host_fused_u64 += 1;
                            }
                            if args.iter().any(|a| ephemeral_pack_u64.contains_key(&a.0)) {
                                st.host_ephemeral_pack += 1;
                            }
                            if matches!(dop, DirectTableOp::PdictPut | DirectTableOp::PdictErase)
                                && dest.is_none_or(|d| matches!(func.kinds[d.0], ValueShape::Result(..)) && dead_ok_results[d.0])
                            {
                                st.host_discard_ok += 1;
                            }
                        }
                        let (call, fuel_cost) = match dop {
                            DirectTableOp::PdictGet => {
                                if let Some(&(_, little)) = dest.and_then(|d| fused_get_map.get(&d.0)) {
                                    let lflag = builder.ins().iconst(types::I8, i64::from(little));
                                    if let Some(k_ne) = try_emit_ephemeral_u64_ne(&mut builder, args[0], &regs, &const_ints, &ephemeral_pack_u64) {
                                        (helpers.call_pdict_get_k8_u64(&mut builder, &[ctx_ptr, k_ne, lflag]), 2i64)
                                    } else {
                                        let (kp, kl) = emit_binary_slice_args(&mut builder, args[0], ephemeral_bin_slot0, 0, &regs, &const_ints, &ephemeral_pack_u64, &ephemeral_blobs, &mut helpers, ctx_ptr, ptr_ty);
                                        (helpers.call_pdict_get_u64_bytes(&mut builder, &[ctx_ptr, kp, kl, lflag]), 2i64)
                                    }
                                } else {
                                    let (kp, kl) = emit_binary_slice_args(&mut builder, args[0], ephemeral_bin_slot0, 0, &regs, &const_ints, &ephemeral_pack_u64, &ephemeral_blobs, &mut helpers, ctx_ptr, ptr_ty);
                                    (helpers.call_pdict_get_bytes(&mut builder, &[ctx_ptr, kp, kl]), 2i64)
                                }
                            }
                            DirectTableOp::PdictPut => {
                                let discard = dest.is_none_or(|d| matches!(func.kinds[d.0], ValueShape::Result(..)) && dead_ok_results[d.0]);
                                if discard
                                    && ephemeral_pack_u64.contains_key(&args[0].0)
                                    && ephemeral_pack_u64.contains_key(&args[1].0)
                                {
                                    let k_ne = try_emit_ephemeral_u64_ne(&mut builder, args[0], &regs, &const_ints, &ephemeral_pack_u64).unwrap();
                                    let v_ne = try_emit_ephemeral_u64_ne(&mut builder, args[1], &regs, &const_ints, &ephemeral_pack_u64).unwrap();
                                    (helpers.call_pdict_put_k8_v8_discard(&mut builder, &[ctx_ptr, k_ne, v_ne]), 2i64)
                                } else {
                                    let (kp, kl) = emit_binary_slice_args(&mut builder, args[0], ephemeral_bin_slot0, 0, &regs, &const_ints, &ephemeral_pack_u64, &ephemeral_blobs, &mut helpers, ctx_ptr, ptr_ty);
                                    let (vp, vl) = emit_binary_slice_args(&mut builder, args[1], ephemeral_bin_slot1, 1, &regs, &const_ints, &ephemeral_pack_u64, &ephemeral_blobs, &mut helpers, ctx_ptr, ptr_ty);
                                    let dflag = builder.ins().iconst(types::I8, i64::from(discard));
                                    (helpers.call_pdict_put_bytes(&mut builder, &[ctx_ptr, kp, kl, vp, vl, dflag]), 2i64)
                                }
                            }
                            DirectTableOp::PdictErase => {
                                let discard = dest.is_none_or(|d| matches!(func.kinds[d.0], ValueShape::Result(..)) && dead_ok_results[d.0]);
                                if discard && ephemeral_pack_u64.contains_key(&args[0].0) {
                                    let k_ne = try_emit_ephemeral_u64_ne(&mut builder, args[0], &regs, &const_ints, &ephemeral_pack_u64).unwrap();
                                    (helpers.call_pdict_erase_k8_discard(&mut builder, &[ctx_ptr, k_ne]), 2i64)
                                } else {
                                    let (kp, kl) = emit_binary_slice_args(&mut builder, args[0], ephemeral_bin_slot0, 0, &regs, &const_ints, &ephemeral_pack_u64, &ephemeral_blobs, &mut helpers, ctx_ptr, ptr_ty);
                                    let dflag = builder.ins().iconst(types::I8, i64::from(discard));
                                    (helpers.call_pdict_erase_bytes(&mut builder, &[ctx_ptr, kp, kl, dflag]), 2i64)
                                }
                            }
                            DirectTableOp::PtermGet => {
                                let (kp, kl) = emit_binary_slice_args(&mut builder, args[0], ephemeral_bin_slot0, 0, &regs, &const_ints, &ephemeral_pack_u64, &ephemeral_blobs, &mut helpers, ctx_ptr, ptr_ty);
                                if let Some(&(_, little)) = dest.and_then(|d| fused_get_map.get(&d.0)) {
                                    let lflag = builder.ins().iconst(types::I8, i64::from(little));
                                    (helpers.call_pterm_get_u64_bytes(&mut builder, &[ctx_ptr, kp, kl, lflag]), 2i64)
                                } else if dest.is_some_and(|d| fused_get_len_sites.contains(&d.0)) {
                                    (helpers.call_pterm_get_len_bytes(&mut builder, &[ctx_ptr, kp, kl]), 2i64)
                                } else {
                                    (helpers.call_pterm_get_bytes(&mut builder, &[ctx_ptr, kp, kl]), 2i64)
                                }
                            }
                            DirectTableOp::PtermPut => {
                                let (kp, kl) = emit_binary_slice_args(&mut builder, args[0], ephemeral_bin_slot0, 0, &regs, &const_ints, &ephemeral_pack_u64, &ephemeral_blobs, &mut helpers, ctx_ptr, ptr_ty);
                                let (vp, vl) = emit_binary_slice_args(&mut builder, args[1], ephemeral_bin_slot1, 1, &regs, &const_ints, &ephemeral_pack_u64, &ephemeral_blobs, &mut helpers, ctx_ptr, ptr_ty);
                                (helpers.call_pterm_put_bytes(&mut builder, &[ctx_ptr, kp, kl, vp, vl]), 2i64)
                            }
                            DirectTableOp::PtermErase => {
                                let (kp, kl) = emit_binary_slice_args(&mut builder, args[0], ephemeral_bin_slot0, 0, &regs, &const_ints, &ephemeral_pack_u64, &ephemeral_blobs, &mut helpers, ctx_ptr, ptr_ty);
                                (helpers.call_pterm_erase_bytes(&mut builder, &[ctx_ptr, kp, kl]), 2i64)
                            }
                            DirectTableOp::TableGet { ordered } => {
                                let id = regs[args[0].0][0];
                                let (kp, kl) = emit_binary_slice_args(&mut builder, args[1], ephemeral_bin_slot0, 0, &regs, &const_ints, &ephemeral_pack_u64, &ephemeral_blobs, &mut helpers, ctx_ptr, ptr_ty);
                                if let Some(&(_, little)) = dest.and_then(|d| fused_get_map.get(&d.0)) {
                                    let flags = u8::from(ordered) | (little << 1);
                                    let fval = builder.ins().iconst(types::I8, i64::from(flags));
                                    (helpers.call_table_get_u64_bytes(&mut builder, &[ctx_ptr, id, kp, kl, fval]), 2i64)
                                } else if dest.is_some_and(|d| fused_get_len_sites.contains(&d.0)) {
                                    let oflag = builder.ins().iconst(types::I8, i64::from(ordered));
                                    (helpers.call_table_get_len_bytes(&mut builder, &[ctx_ptr, id, kp, kl, oflag]), 2i64)
                                } else {
                                    let oflag = builder.ins().iconst(types::I8, i64::from(ordered));
                                    (helpers.call_table_get_bytes(&mut builder, &[ctx_ptr, id, kp, kl, oflag]), 2i64)
                                }
                            }
                            DirectTableOp::TablePut { ordered, if_absent } => {
                                let id = regs[args[0].0][0];
                                let (kp, kl) = emit_binary_slice_args(&mut builder, args[1], ephemeral_bin_slot0, 0, &regs, &const_ints, &ephemeral_pack_u64, &ephemeral_blobs, &mut helpers, ctx_ptr, ptr_ty);
                                let (vp, vl) = emit_binary_slice_args(&mut builder, args[2], ephemeral_bin_slot1, 1, &regs, &const_ints, &ephemeral_pack_u64, &ephemeral_blobs, &mut helpers, ctx_ptr, ptr_ty);
                                let flags = (u8::from(ordered)) | (u8::from(if_absent) << 1);
                                let fval = builder.ins().iconst(types::I8, i64::from(flags));
                                (helpers.call_table_put_bytes(&mut builder, &[ctx_ptr, id, kp, kl, vp, vl, fval]), 2i64)
                            }
                            DirectTableOp::TableRemove { ordered } => {
                                let id = regs[args[0].0][0];
                                let (kp, kl) = emit_binary_slice_args(&mut builder, args[1], ephemeral_bin_slot0, 0, &regs, &const_ints, &ephemeral_pack_u64, &ephemeral_blobs, &mut helpers, ctx_ptr, ptr_ty);
                                let oflag = builder.ins().iconst(types::I8, i64::from(ordered));
                                (helpers.call_table_remove_bytes(&mut builder, &[ctx_ptr, id, kp, kl, oflag]), 2i64)
                            }
                            DirectTableOp::OrderedFirst => {
                                let id = regs[args[0].0][0];
                                if let Some(&(_, little)) = dest.and_then(|d| fused_walk.call_map.get(&d.0)) {
                                    let zp = builder.ins().iconst(ptr_ty, 0);
                                    let fl = builder.ins().iconst(types::I8, i64::from(little | 2));
                                    let no_reuse = builder.ins().iconst(types::I64, -1i64);
                                    (helpers.call_ordered_walk_u64_bytes(&mut builder, &[ctx_ptr, id, zp, zp, fl, no_reuse]), 2i64)
                                } else {
                                    let rev = builder.ins().iconst(types::I8, 0);
                                    (helpers.call_ordered_first_bytes(&mut builder, &[ctx_ptr, id, rev]), 2i64)
                                }
                            }
                            DirectTableOp::OrderedLast => {
                                let id = regs[args[0].0][0];
                                if let Some(&(_, little)) = dest.and_then(|d| fused_walk.call_map.get(&d.0)) {
                                    let zp = builder.ins().iconst(ptr_ty, 0);
                                    let fl = builder.ins().iconst(types::I8, i64::from(little | 2 | 4));
                                    let no_reuse = builder.ins().iconst(types::I64, -1i64);
                                    (helpers.call_ordered_walk_u64_bytes(&mut builder, &[ctx_ptr, id, zp, zp, fl, no_reuse]), 2i64)
                                } else {
                                    let rev = builder.ins().iconst(types::I8, 1);
                                    (helpers.call_ordered_first_bytes(&mut builder, &[ctx_ptr, id, rev]), 2i64)
                                }
                            }
                            DirectTableOp::OrderedNext => {
                                let id = regs[args[0].0][0];
                                let (kp, kl) = emit_binary_slice_args(&mut builder, args[1], ephemeral_bin_slot0, 0, &regs, &const_ints, &ephemeral_pack_u64, &ephemeral_blobs, &mut helpers, ctx_ptr, ptr_ty);
                                if let Some(&(_, little)) = dest.and_then(|d| fused_walk.call_map.get(&d.0)) {
                                    let fl = builder.ins().iconst(types::I8, i64::from(little));
                                    let reuse_h = if dest.is_some_and(|d| fused_walk.reuse_key_calls.contains(&d.0)) {
                                        regs[args[1].0][0]
                                    } else {
                                        builder.ins().iconst(types::I64, -1i64)
                                    };
                                    (helpers.call_ordered_walk_u64_bytes(&mut builder, &[ctx_ptr, id, kp, kl, fl, reuse_h]), 2i64)
                                } else {
                                    let rev = builder.ins().iconst(types::I8, 0);
                                    (helpers.call_ordered_next_bytes(&mut builder, &[ctx_ptr, id, kp, kl, rev]), 2i64)
                                }
                            }
                            DirectTableOp::OrderedPrev => {
                                let id = regs[args[0].0][0];
                                let (kp, kl) = emit_binary_slice_args(&mut builder, args[1], ephemeral_bin_slot0, 0, &regs, &const_ints, &ephemeral_pack_u64, &ephemeral_blobs, &mut helpers, ctx_ptr, ptr_ty);
                                if let Some(&(_, little)) = dest.and_then(|d| fused_walk.call_map.get(&d.0)) {
                                    let fl = builder.ins().iconst(types::I8, i64::from(little | 4));
                                    let reuse_h = if dest.is_some_and(|d| fused_walk.reuse_key_calls.contains(&d.0)) {
                                        regs[args[1].0][0]
                                    } else {
                                        builder.ins().iconst(types::I64, -1i64)
                                    };
                                    (helpers.call_ordered_walk_u64_bytes(&mut builder, &[ctx_ptr, id, kp, kl, fl, reuse_h]), 2i64)
                                } else {
                                    let rev = builder.ins().iconst(types::I8, 1);
                                    (helpers.call_ordered_next_bytes(&mut builder, &[ctx_ptr, id, kp, kl, rev]), 2i64)
                                }
                            }
                            DirectTableOp::AtomicLoadU64 => {
                                let op_c = builder.ins().iconst(types::I8, 0);
                                let id = regs[args[0].0][0];
                                let zero = builder.ins().iconst(types::I64, 0);
                                (helpers.call_atomic_u64(&mut builder, &[ctx_ptr, op_c, id, zero]), 1i64)
                            }
                            DirectTableOp::AtomicStoreU64 => {
                                let op_c = builder.ins().iconst(types::I8, 1);
                                let id = regs[args[0].0][0];
                                let val = regs[args[1].0][0];
                                (helpers.call_atomic_u64(&mut builder, &[ctx_ptr, op_c, id, val]), 1i64)
                            }
                            DirectTableOp::AtomicFetchAddU64 => {
                                let op_c = builder.ins().iconst(types::I8, 2);
                                let id = regs[args[0].0][0];
                                let val = regs[args[1].0][0];
                                (helpers.call_atomic_u64(&mut builder, &[ctx_ptr, op_c, id, val]), 1i64)
                            }
                            DirectTableOp::AtomicArrayLoadU64 => {
                                let op_c = builder.ins().iconst(types::I8, 0);
                                let id = regs[args[0].0][0];
                                let idx = regs[args[1].0][0];
                                let zero = builder.ins().iconst(types::I64, 0);
                                (helpers.call_atomic_array_u64(&mut builder, &[ctx_ptr, op_c, id, idx, zero]), 1i64)
                            }
                            DirectTableOp::AtomicArrayStoreU64 => {
                                let op_c = builder.ins().iconst(types::I8, 1);
                                let id = regs[args[0].0][0];
                                let idx = regs[args[1].0][0];
                                let val = regs[args[2].0][0];
                                (helpers.call_atomic_array_u64(&mut builder, &[ctx_ptr, op_c, id, idx, val]), 1i64)
                            }
                            DirectTableOp::AtomicArrayFetchAddU64 => {
                                let op_c = builder.ins().iconst(types::I8, 2);
                                let id = regs[args[0].0][0];
                                let idx = regs[args[1].0][0];
                                let val = regs[args[2].0][0];
                                (helpers.call_atomic_array_u64(&mut builder, &[ctx_ptr, op_c, id, idx, val]), 1i64)
                            }
                            DirectTableOp::EtsInsertU64_4 => {
                                let id = regs[args[0].0][0];
                                let c0 = regs[args[1].0][0];
                                let c1 = regs[args[2].0][0];
                                let c2 = regs[args[3].0][0];
                                let c3 = regs[args[4].0][0];
                                (helpers.call_ets_insert_u64_4(&mut builder, &[ctx_ptr, id, c0, c1, c2, c3]), 1i64)
                            }
                            DirectTableOp::EtsLookupElementU64 => {
                                let id = regs[args[0].0][0];
                                let key = regs[args[1].0][0];
                                let col = regs[args[2].0][0];
                                (helpers.call_ets_lookup_element_u64(&mut builder, &[ctx_ptr, id, key, col]), 1i64)
                            }
                            DirectTableOp::EtsUpdateCounterU64 => {
                                let id = regs[args[0].0][0];
                                let key = regs[args[1].0][0];
                                let col = regs[args[2].0][0];
                                let delta = regs[args[3].0][0];
                                (helpers.call_ets_update_counter_u64(&mut builder, &[ctx_ptr, id, key, col, delta]), 1i64)
                            }
                            DirectTableOp::EtsUpdateElementU64 => {
                                let id = regs[args[0].0][0];
                                let key = regs[args[1].0][0];
                                let col = regs[args[2].0][0];
                                let val = regs[args[3].0][0];
                                (helpers.call_ets_update_element_u64(&mut builder, &[ctx_ptr, id, key, col, val]), 1i64)
                            }
                            DirectTableOp::EtsMemberU64 => {
                                let id = regs[args[0].0][0];
                                let key = regs[args[1].0][0];
                                (helpers.call_ets_member_u64(&mut builder, &[ctx_ptr, id, key]), 1i64)
                            }
                            DirectTableOp::EtsDeleteU64 => {
                                let id = regs[args[0].0][0];
                                let key = regs[args[1].0][0];
                                (helpers.call_ets_delete_u64(&mut builder, &[ctx_ptr, id, key]), 1i64)
                            }
                            DirectTableOp::CacheGet => {
                                let id = regs[args[0].0][0];
                                let (kp, kl) = emit_binary_slice_args(&mut builder, args[1], ephemeral_bin_slot0, 0, &regs, &const_ints, &ephemeral_pack_u64, &ephemeral_blobs, &mut helpers, ctx_ptr, ptr_ty);
                                if let Some(&(_, little)) = dest.and_then(|d| fused_get_map.get(&d.0)) {
                                    let lflag = builder.ins().iconst(types::I8, i64::from(little));
                                    (helpers.call_cache_get_u64_bytes(&mut builder, &[ctx_ptr, id, kp, kl, lflag]), 2i64)
                                } else {
                                    (helpers.call_cache_get_bytes(&mut builder, &[ctx_ptr, id, kp, kl]), 2i64)
                                }
                            }
                            DirectTableOp::CachePut { with_ttl } => {
                                let id = regs[args[0].0][0];
                                let (kp, kl) = emit_binary_slice_args(&mut builder, args[1], ephemeral_bin_slot0, 0, &regs, &const_ints, &ephemeral_pack_u64, &ephemeral_blobs, &mut helpers, ctx_ptr, ptr_ty);
                                let (vp, vl) = emit_binary_slice_args(&mut builder, args[2], ephemeral_bin_slot1, 1, &regs, &const_ints, &ephemeral_pack_u64, &ephemeral_blobs, &mut helpers, ctx_ptr, ptr_ty);
                                let ttl = if with_ttl { regs[args[3].0][0] } else { builder.ins().iconst(types::I64, 0) };
                                let wflag = builder.ins().iconst(types::I8, i64::from(with_ttl));
                                (helpers.call_cache_put_bytes(&mut builder, &[ctx_ptr, id, kp, kl, vp, vl, ttl, wflag]), 2i64)
                            }
                            DirectTableOp::CacheKeyOp { op } => {
                                let id = regs[args[0].0][0];
                                let (kp, kl) = emit_binary_slice_args(&mut builder, args[1], ephemeral_bin_slot0, 0, &regs, &const_ints, &ephemeral_pack_u64, &ephemeral_blobs, &mut helpers, ctx_ptr, ptr_ty);
                                let opv = builder.ins().iconst(types::I8, i64::from(op));
                                (helpers.call_cache_key_op_bytes(&mut builder, &[ctx_ptr, id, kp, kl, opv]), 2i64)
                            }
                            DirectTableOp::BagKvOp { duplicate, op } => {
                                let id = regs[args[0].0][0];
                                let (kp, kl) = emit_binary_slice_args(&mut builder, args[1], ephemeral_bin_slot0, 0, &regs, &const_ints, &ephemeral_pack_u64, &ephemeral_blobs, &mut helpers, ctx_ptr, ptr_ty);
                                let (vp, vl) = emit_binary_slice_args(&mut builder, args[2], ephemeral_bin_slot1, 1, &regs, &const_ints, &ephemeral_pack_u64, &ephemeral_blobs, &mut helpers, ctx_ptr, ptr_ty);
                                let flags = u8::from(duplicate) | (op << 1);
                                let fval = builder.ins().iconst(types::I8, i64::from(flags));
                                (helpers.call_bag_kv_bytes(&mut builder, &[ctx_ptr, id, kp, kl, vp, vl, fval]), 2i64)
                            }
                            DirectTableOp::ZSetScoreOp { incr } => {
                                let id = regs[args[0].0][0];
                                let (mp, ml) = emit_binary_slice_args(&mut builder, args[1], ephemeral_bin_slot0, 0, &regs, &const_ints, &ephemeral_pack_u64, &ephemeral_blobs, &mut helpers, ctx_ptr, ptr_ty);
                                let raw_score = regs[args[2].0][0];
                                let score_ty = builder.func.dfg.value_type(raw_score);
                                let score_bits = pack_slot_to_i64(&mut builder, raw_score, score_ty);
                                let iflag = builder.ins().iconst(types::I8, i64::from(incr));
                                (helpers.call_zset_score_bytes(&mut builder, &[ctx_ptr, id, mp, ml, score_bits, iflag]), 2i64)
                            }
                            DirectTableOp::ZSetMemberOp { op } => {
                                let id = regs[args[0].0][0];
                                let (mp, ml) = emit_binary_slice_args(&mut builder, args[1], ephemeral_bin_slot0, 0, &regs, &const_ints, &ephemeral_pack_u64, &ephemeral_blobs, &mut helpers, ctx_ptr, ptr_ty);
                                let opv = builder.ins().iconst(types::I8, i64::from(op));
                                (helpers.call_zset_member_bytes(&mut builder, &[ctx_ptr, id, mp, ml, opv]), 2i64)
                            }
                        };
                        let cur_f = fuel.get(&mut builder);
                        let next_f = builder.ins().iadd_imm(cur_f, -fuel_cost);
                        fuel.set(&mut builder, next_f);
                        let status = builder.inst_results(call)[0];
                        let next = builder.create_block();
                        builder.ins().brif(status, op_fault_block, &[status], next, &[]);
                        builder.switch_to_block(next);
                        if let Some(dest) = dest {
                            if let Some(&(bin_r, _)) = fused_get_map.get(&dest.0) {
                                let unpacked_val = load_slot(&mut builder, ctx_ptr, OFF_RET_SLOTS, 16);
                                let actual_len = load_slot(&mut builder, ctx_ptr, OFF_RET_SLOTS, 24);
                                fused_get_unpacked_val.insert(bin_r, unpacked_val);
                                fused_get_actual_len.insert(bin_r, actual_len);
                            }
                            if let Some(&(group_idx, _)) = fused_walk.call_map.get(&dest.0) {
                                let actual_len = builder.ins().load(types::I64, MemFlags::trusted(), ctx_ptr, super::OFF_WIDE_TMP);
                                builder.def_var(walk_len_vars[group_idx], actual_len);
                            }
                            let layout = ShapeLayout::of(&func.kinds[dest.0]).ok_or("unsupported host result")?;
                            let discard = matches!(dop, DirectTableOp::PdictPut | DirectTableOp::PdictErase)
                                && matches!(func.kinds[dest.0], ValueShape::Result(..))
                                && dead_ok_results[dest.0];
                            let ret_base = slot_base(&mut builder, ctx_ptr, OFF_RET_SLOTS);
                            regs[dest.0] = layout.slots.into_iter().enumerate().map(|(i, ty)| {
                                if discard && i >= 2 {
                                    // Slot 2+ is dead Ok payload (slot 0 = Result tag, slot 1 = Err text handle).
                                    builder.ins().iconst(ty, 0)
                                } else {
                                    let raw = builder.ins().load(types::I64, MemFlags::trusted(), ret_base, 8 * i as i32);
                                    unpack_slot_from_i64(&mut builder, raw, ty)
                                }
                            }).collect();
                        }
                        continue;
                    }
                    if let Some(st) = jit_stats.as_mut() {
                        st.host_generic += 1;
                        if !st.generic_host_names.iter().any(|n| n == name) {
                            st.generic_host_names.push(name.clone());
                        }
                    }
                    let move_mask = vector_plan.as_ref().map_or(0u64, |vp| vp.call_move_mask(b_idx, op_idx));
                    let id = super::host_call::intern(host_calls, name, func, args, dest, move_mask)?;
                    if let (Some(dest), Some(spec)) = (dest, super::host_call::inline_const_table_spec(host_calls, id)) {
                        let layout = ShapeLayout::of(&func.kinds[dest.0]).ok_or("unsupported host result")?;
                        if args.len() == 1 && regs[args[0].0].len() == 1 && layout.slots.len() == 1 {
                            let raw_arg = regs[args[0].0][0];
                            let arg_ty = builder.func.dfg.value_type(raw_arg);
                            let key = pack_slot_to_i64(&mut builder, raw_arg, arg_ty);
                            let res_ty = layout.slots[0];
                            match spec {
                                super::host_call::InlineConstTable::DenseScalar { min, signed_key, ptr, len, default_val } => {
                                    let min_v = builder.ins().iconst(types::I64, min);
                                    let ge_cc = if signed_key { IntCC::SignedGreaterThanOrEqual } else { IntCC::UnsignedGreaterThanOrEqual };
                                    let ge_min = builder.ins().icmp(ge_cc, key, min_v);
                                    let delta = builder.ins().isub(key, min_v);
                                    let len_v = builder.ins().iconst(types::I64, len as i64);
                                    let lt_len = builder.ins().icmp(IntCC::UnsignedLessThan, delta, len_v);
                                    let in_bounds = builder.ins().band(ge_min, lt_len);
                                    let hit_blk = builder.create_block();
                                    let miss_blk = builder.create_block();
                                    let merge_blk = builder.create_block();
                                    builder.append_block_param(merge_blk, types::I64);
                                    builder.ins().brif(in_bounds, hit_blk, &[], miss_blk, &[]);

                                    builder.switch_to_block(hit_blk);
                                    let ptr_ty = builder.func.dfg.value_type(ctx_ptr); let base = builder.ins().iconst(ptr_ty, ptr as i64);
                                    let byte_off = builder.ins().ishl_imm(delta, 3);
                                    let addr = builder.ins().iadd(base, byte_off);
                                    let loaded = builder.ins().load(types::I64, MemFlags::trusted(), addr, 0);
                                    builder.ins().jump(merge_blk, &[loaded]);

                                    builder.switch_to_block(miss_blk);
                                    let def_v = builder.ins().iconst(types::I64, default_val as i64);
                                    builder.ins().jump(merge_blk, &[def_v]);

                                    builder.switch_to_block(merge_blk);
                                    let raw = builder.block_params(merge_blk)[0];
                                    regs[dest.0] = vec![unpack_slot_from_i64(&mut builder, raw, res_ty)];
                                    continue;
                                }
                                super::host_call::InlineConstTable::OpenHashScalar { ptr, shift, empty_key, default_val } => {
                                    let hash = builder.ins().imul_imm(key, 0x517c_c1b7_2722_0a95u64 as i64);
                                    let slot = builder.ins().ushr_imm(hash, i64::from(shift));
                                    let ptr_ty = builder.func.dfg.value_type(ctx_ptr); let base = builder.ins().iconst(ptr_ty, ptr as i64);
                                    let byte_off = builder.ins().ishl_imm(slot, 4);
                                    let entry_addr = builder.ins().iadd(base, byte_off);
                                    let k0 = builder.ins().load(types::I64, MemFlags::trusted(), entry_addr, 0);
                                    let empty_v = builder.ins().iconst(types::I64, empty_key as i64);
                                    let is_empty = builder.ins().icmp(IntCC::Equal, k0, empty_v);

                                    let check_hit_blk = builder.create_block();
                                    let hit_blk = builder.create_block();
                                    let miss_blk = builder.create_block();
                                    let slow_blk = builder.create_block();
                                    let merge_blk = builder.create_block();
                                    builder.append_block_param(merge_blk, types::I64);
                                    builder.ins().brif(is_empty, miss_blk, &[], check_hit_blk, &[]);

                                    builder.switch_to_block(check_hit_blk);
                                    let is_hit = builder.ins().icmp(IntCC::Equal, k0, key);
                                    builder.ins().brif(is_hit, hit_blk, &[], slow_blk, &[]);

                                    builder.switch_to_block(hit_blk);
                                    let v0 = builder.ins().load(types::I64, MemFlags::trusted(), entry_addr, 8);
                                    builder.ins().jump(merge_blk, &[v0]);

                                    builder.switch_to_block(miss_blk);
                                    let def_v = builder.ins().iconst(types::I64, default_val as i64);
                                    builder.ins().jump(merge_blk, &[def_v]);

                                    builder.switch_to_block(slow_blk);
                                    store_slot(&mut builder, ctx_ptr, OFF_ARG_SLOTS, 0, key);
                                    let id_v = builder.ins().iconst(types::I32, i64::from(id));
                                    let call = helpers.call_host_call(&mut builder, &[ctx_ptr, id_v]);
                                    let status = builder.inst_results(call)[0];
                                    let slow_ok = builder.create_block();
                                    builder.ins().brif(status, op_fault_block, &[status], slow_ok, &[]);
                                    builder.switch_to_block(slow_ok);
                                    let slow_raw = load_slot(&mut builder, ctx_ptr, OFF_RET_SLOTS, 0);
                                    builder.ins().jump(merge_blk, &[slow_raw]);

                                    builder.switch_to_block(merge_blk);
                                    let raw = builder.block_params(merge_blk)[0];
                                    regs[dest.0] = vec![unpack_slot_from_i64(&mut builder, raw, res_ty)];
                                    continue;
                                }
                            }
                        }
                    }
                    let mut offset = 0;
                    for arg in args {
                        for &value in &regs[arg.0] {
                            let ty = builder.func.dfg.value_type(value);
                            let raw = pack_slot_to_i64(&mut builder, value, ty);
                            store_slot(&mut builder, ctx_ptr, OFF_ARG_SLOTS, offset, raw);
                            offset += 8;
                        }
                    }
                    let id = builder.ins().iconst(types::I32, i64::from(id));
                    let call = helpers.call_host_call(&mut builder, &[ctx_ptr, id]);
                    let status = builder.inst_results(call)[0];
                    let next = builder.create_block();
                    builder.ins().brif(status, op_fault_block, &[status], next, &[]);
                    builder.switch_to_block(next);
                    if let Some(dest) = dest {
                        let layout = ShapeLayout::of(&func.kinds[dest.0]).ok_or("unsupported host result")?;
                        regs[dest.0] = layout.slots.into_iter().enumerate().map(|(i, ty)| {
                            let raw = load_slot(&mut builder, ctx_ptr, OFF_RET_SLOTS, 8*i as i32);
                            unpack_slot_from_i64(&mut builder, raw, ty)
                        }).collect();
                    }
                }
                Op::Call { name, args, .. } | Op::CallUnit { name, args } if bridged_callees.contains(name.as_str()) => {
                    let dest = match op { Op::Call { dest, .. } => Some(*dest), _ => None };
                    let id = super::host_call::intern_resumable_bridge(host_calls, name, func, b_idx, op_idx, args, dest)?;
                    let mut offset = 0;
                    for arg in args {
                        for &value in &regs[arg.0] {
                            let ty = builder.func.dfg.value_type(value);
                            let raw = pack_slot_to_i64(&mut builder, value, ty);
                            store_slot(&mut builder, ctx_ptr, OFF_ARG_SLOTS, offset, raw);
                            offset += 8;
                        }
                    }
                    builder.ins().store(MemFlags::trusted(), next_rem, ctx_ptr, super::OFF_CALL_REM_DEPTH);
                    let id = builder.ins().iconst(types::I32, i64::from(id));
                    let call = helpers.call_host_call(&mut builder, &[ctx_ptr, id]);
                    let status = builder.inst_results(call)[0];
                    let next = builder.create_block();
                    builder.ins().brif(status, op_fault_block, &[status], next, &[]);
                    builder.switch_to_block(next);
                    if let Some(dest) = dest {
                        let layout = ShapeLayout::of(&func.kinds[dest.0]).ok_or("unsupported bridge result")?;
                        regs[dest.0] = layout.slots.into_iter().enumerate().map(|(i, ty)| {
                            let raw = load_slot(&mut builder, ctx_ptr, OFF_RET_SLOTS, 8 * i as i32);
                            unpack_slot_from_i64(&mut builder, raw, ty)
                        }).collect();
                    }
                }
                Op::Call { dest, name, args } => {
                    block_bin_hdrs.clear();
                    if name == celc_mir::nested::EXC_CLASS_INTRINSIC {
                        let v = builder.ins().load(types::I64, MemFlags::trusted(), ctx_ptr, OFF_EXC_CLASS);
                        regs[dest.0] = vec![v];
                        continue;
                    }
                    if name == celc_mir::nested::EXC_REASON_INTRINSIC {
                        let v = builder.ins().load(types::I64, MemFlags::trusted(), ctx_ptr, OFF_EXC_REASON_ATOM);
                        regs[dest.0] = vec![v];
                        continue;
                    }
                    if name == celc_mir::nested::EXC_SAVED_TRACE_INTRINSIC {
                        let call = helpers.call_exc_saved_trace(&mut builder, &[ctx_ptr]);
                        let h = builder.inst_results(call)[0];
                        super::ops::check_ctx_fault(&mut builder, ctx_ptr, op_fault_block);
                        regs[dest.0] = vec![h];
                        continue;
                    }
                    if name == celc_mir::nested::EXC_TRACE_INTRINSIC {
                        let call = helpers.call_exc_trace(&mut builder, &[ctx_ptr]);
                        let h = builder.inst_results(call)[0];
                        super::ops::check_ctx_fault(&mut builder, ctx_ptr, op_fault_block);
                        regs[dest.0] = vec![h];
                        continue;
                    }
                    if let Some(limit) = recursive_base.filter(|_| name == &func.name) {
                        let arg = regs[args[0].0][0];
                        let stop = builder.ins().icmp_imm(IntCC::UnsignedLessThan, arg, limit as i64);
                        let base = builder.create_block();
                        let recurse = builder.create_block();
                        let done = builder.create_block();
                        builder.append_block_param(done, types::I64);
                        builder.ins().brif(stop, base, &[], recurse, &[]);
                        builder.switch_to_block(base);
                        if recursive_frames {
                            enter_scalar_recursion(&mut builder, ctx_ptr, next_rem, func, op_fault_block, false);
                        } else {
                            enter_frame(&mut builder, ctx_ptr, next_rem, op_fault_block, false);
                            reserve_frame(&mut builder, ctx_ptr, op_fault_block, func, false);
                        }
                        charge_block(&mut builder, ctx_ptr, costs[0], helpers.safepoint, op_fault_block);
                        builder.ins().jump(done, &[arg]);
                        builder.switch_to_block(recurse);
                        let call = fuel.guest_call(&mut builder, callee_refs[name], &[ctx_ptr, next_rem, arg]);
                        let status = builder.inst_results(call)[0];
                        let value = builder.inst_results(call)[1];
                        builder.ins().brif(status, op_fault_block, &[status], done, &[value]);
                        builder.switch_to_block(done);
                        regs[dest.0] = vec![builder.block_params(done)[0]];
                        continue;
                    }
                    // Inline std_term::box_term / unbox_term directly to TermArena C-ABI fast paths.
                    if args.len() == 1 {
                        let term_fn = strip_std_term_fn(name);
                        if let Some(tf) = term_fn {
                            let is_box = tf == "box_term" || tf.starts_with("box_term__");
                            let is_unbox = tf == "unbox_term" || tf.starts_with("unbox_term__");
                            if (is_box || is_unbox) && host_heap_ops.is_some() {
                                let term_op_info = functions.get(name.as_str()).and_then(|callee_fn| {
                                    callee_fn.blocks.iter().flat_map(|b| &b.operations).find_map(|cop| {
                                        if let Op::Call { name: cname, .. } = cop {
                                            if classify_heap_intrinsic(cname.as_str()).is_some() {
                                                return super::host_heap::intern_std_term_op(
                                                    host_heap_ops.as_deref_mut().unwrap(),
                                                    cname.as_str(),
                                                );
                                            }
                                        }
                                        None
                                    })
                                });
                                if let Some((op_id, shape_id, true)) = term_op_info.filter(|_| is_box) {
                                    let _ = op_id;
                                    let dest_layout = ShapeLayout::of(&func.kinds[dest.0])
                                        .ok_or("unsupported term box_term dest shape")?;
                                    if regs[args[0].0].len() == 3 && dest_layout.slots.len() >= 2 {
                                        let arg_vals = &regs[args[0].0];
                                        let ty0 = builder.func.dfg.value_type(arg_vals[0]); let tag = pack_slot_to_i64(&mut builder, arg_vals[0], ty0);
                                        let ty1 = builder.func.dfg.value_type(arg_vals[1]); let w0 = pack_slot_to_i64(&mut builder, arg_vals[1], ty1);
                                        let ty2 = builder.func.dfg.value_type(arg_vals[2]); let w1 = pack_slot_to_i64(&mut builder, arg_vals[2], ty2);
                                        let sid = builder.ins().iconst(types::I32, i64::from(shape_id));
                                        let call = helpers.call_term_box_fast(&mut builder, &[ctx_ptr, sid, tag, w0, w1]);
                                        let h = builder.inst_results(call)[0];
                                        let failed = builder.ins().icmp_imm(IntCC::Equal, h, -1);
                                        let fault_tramp = builder.create_block();
                                        builder.set_cold_block(fault_tramp);
                                        let ok_blk = builder.create_block();
                                        builder.ins().brif(failed, fault_tramp, &[], ok_blk, &[]);
                                        builder.switch_to_block(fault_tramp);
                                        let raw_f = builder.ins().load(types::I32, MemFlags::trusted(), ctx_ptr, OFF_FAULT);
                                        let f8 = builder.ins().ireduce(types::I8, raw_f);
                                        builder.ins().jump(op_fault_block, &[f8]);
                                        builder.switch_to_block(ok_blk);
                                        let mut res_vals = Vec::with_capacity(dest_layout.slots.len());
                                        let z0 = builder.ins().iconst(types::I64, 0); res_vals.push(unpack_slot_from_i64(&mut builder, z0, dest_layout.slots[0]));
                                        res_vals.push(unpack_slot_from_i64(&mut builder, h, dest_layout.slots[1]));
                                        for &ty in &dest_layout.slots[2..] {
                                            let zpad = builder.ins().iconst(types::I64, 0); res_vals.push(unpack_slot_from_i64(&mut builder, zpad, ty));
                                        }
                                        regs[dest.0] = res_vals;
                                        const_tags[dest.0] = Some(0);
                                        continue;
                                    }
                                }
                                if let Some((op_id, shape_id, false)) = term_op_info.filter(|_| is_unbox) {
                                    let dest_layout = ShapeLayout::of(&func.kinds[dest.0])
                                        .ok_or("unsupported term unbox_term dest shape")?;
                                    if regs[args[0].0].len() == 1 && dest_layout.slots.len() == 4 {
                                        let elide = dead_ok_results[dest.0] || elided_clones.contains(dest);
                                        regs[dest.0] = emit_inline_term_unbox(
                                            &mut builder,
                                            &mut helpers,
                                            ctx_ptr,
                                            op_fault_block,
                                            op_id,
                                            shape_id,
                                            regs[args[0].0][0],
                                            elide,
                                            &dest_layout.slots,
                                        );
                                        continue;
                                    }
                                }
                            }
                        }
                    }
                    // Inline std_list fast-path helpers for both heap_cells and host_heap modes.
                    {
                        let base_name = name.strip_prefix("__cel_mono_").unwrap_or(name);
                        let list_fn = base_name
                            .strip_prefix("std::list::")
                            .or_else(|| base_name.strip_prefix("list::"))
                            .or_else(|| base_name.strip_prefix("std_list::"))
                            .or_else(|| base_name.strip_prefix("std_list__"))
                            .or_else(|| base_name.strip_prefix("__cel_mod_3_std_4_list__"))
                            .or_else(|| base_name.strip_prefix("__cel_mod_4_list__"));
                        if let Some(lf) = list_fn {
                            if lf.starts_with("pattern_is_cons") && args.len() == 1 {
                                let tag = regs[args[0].0][0];
                                let is_cons = if builder.func.dfg.value_type(tag) == types::I64 {
                                    tag
                                } else {
                                    builder.ins().uextend(types::I64, tag)
                                };
                                regs[dest.0] = vec![is_cons];
                                continue;
                            }
                            if lf.starts_with("pattern_head") && args.len() == 1 {
                                let dest_layout = ShapeLayout::of(&func.kinds[dest.0])
                                    .ok_or("unsupported list pattern_head dest shape")?;
                                let n = dest_layout.slots.len();
                                if regs[args[0].0].len() > n {
                                    let mut vals = Vec::with_capacity(n);
                                    for (i, &ty) in dest_layout.slots.iter().enumerate() {
                                        vals.push(unpack_slot_from_i64(&mut builder, regs[args[0].0][1 + i], ty));
                                    }
                                    regs[dest.0] = vals;
                                    continue;
                                }
                            }
                            let is_pattern_tail = lf.starts_with("pattern_tail");
                            let is_read_pattern_tail = lf.starts_with("read_pattern_tail");
                            if (is_pattern_tail || is_read_pattern_tail)
                                && args.len() == 1
                                && !needs_deep_clone(&func.kinds[dest.0])
                            {
                                let dest_layout = ShapeLayout::of(&func.kinds[dest.0])
                                    .ok_or("unsupported list pattern_tail dest shape")?;
                                let n_slots = dest_layout.slots.len();
                                let arg_ok = if is_read_pattern_tail {
                                    regs[args[0].0].len() == 1
                                } else {
                                    regs[args[0].0].len() >= 2
                                };
                                if n_slots <= 4 && arg_ok {
                                    let handle = *regs[args[0].0].last().unwrap();
                                    let is_cons = if is_read_pattern_tail {
                                        builder.ins().iconst(types::I8, 1)
                                    } else {
                                        let tag = regs[args[0].0][0];
                                        builder.ins().icmp_imm(IntCC::NotEqual, tag, 0)
                                    };
                                    let fast_blk = builder.create_block();
                                    let slow_blk = builder.create_block();
                                    builder.set_cold_block(slow_blk);
                                    let done_blk = builder.create_block();
                                    for &ty in &dest_layout.slots {
                                        builder.append_block_param(done_blk, ty);
                                    }
                                    let dest_uses_host = shape_uses_host_heap(&func.kinds[dest.0], host_heap_ops.is_some());
                                    if let Some(ops) = host_heap_ops.as_deref_mut().filter(|_| dest_uses_host) {
                                        let check_meta = builder.create_block();
                                        let compact_tag = super::host_heap::is_compact_tag_shape(&func.kinds[dest.0]);
                                        let shape_id = super::host_heap::intern_shape_id(ops, &func.kinds[dest.0]);
                                        let expected_low = super::host_heap::expected_meta_low(shape_id, false, compact_tag) as i64;
                                        let (cur_len, cells_ptr_hoisted) = match hoisted_host_heap_view {
                                            Some((l, p)) => (l, Some(p)),
                                            None => (
                                                builder.ins().load(types::I64, MemFlags::trusted(), ctx_ptr, OFF_HOST_CELLS_LEN),
                                                None,
                                            ),
                                        };
                                        let in_bounds = builder.ins().icmp(IntCC::UnsignedLessThan, handle, cur_len);
                                        let ok = builder.ins().band(is_cons, in_bounds);
                                        builder.ins().brif(ok, check_meta, &[], slow_blk, &[]);
                                        builder.switch_to_block(check_meta);
                                        let cells_ptr = cells_ptr_hoisted.unwrap_or_else(|| {
                                            builder.ins().load(types::I64, MemFlags::trusted(), ctx_ptr, OFF_HOST_CELLS_PTR)
                                        });
                                        let byte_off = builder.ins().ishl_imm(handle, 5);
                                        let cell_ptr = builder.ins().iadd(cells_ptr, byte_off);
                                        let low = builder.ins().uload32(MemFlags::trusted(), cell_ptr, 0);
                                        let meta_key = if compact_tag {
                                            builder.ins().band_imm(low, 0x00FF_FFFF)
                                        } else {
                                            low
                                        };
                                        let is_fast = builder.ins().icmp_imm(IntCC::Equal, meta_key, expected_low);
                                        builder.ins().brif(is_fast, fast_blk, &[], slow_blk, &[]);
                                        builder.switch_to_block(fast_blk);
                                        let mut fast_vals = Vec::with_capacity(n_slots);
                                        if compact_tag {
                                            let tag_raw = builder.ins().ushr_imm(low, 24);
                                            fast_vals.push(unpack_slot_from_i64(&mut builder, tag_raw, dest_layout.slots[0]));
                                            for (i, &ty) in dest_layout.slots[1..].iter().enumerate() {
                                                let raw = builder.ins().load(types::I64, MemFlags::trusted(), cell_ptr, 8 + (i as i32) * 8);
                                                fast_vals.push(unpack_slot_from_i64(&mut builder, raw, ty));
                                            }
                                        } else {
                                            for (i, &ty) in dest_layout.slots.iter().enumerate() {
                                                let raw = builder.ins().load(types::I64, MemFlags::trusted(), cell_ptr, 8 + (i as i32) * 8);
                                                fast_vals.push(unpack_slot_from_i64(&mut builder, raw, ty));
                                            }
                                        }
                                        builder.ins().jump(done_blk, &fast_vals);
                                    } else if n_slots == 3 {
                                        let (pure_len_hoisted, data_ptr_hoisted, cons_bytes_len, cons_ptr_biased_hoisted, cons_bit) =
                                            match hoisted_heap_view {
                                                Some((p, d, cl, cpb, cb)) => (Some(p), Some(d), cl, Some(cpb), cb),
                                                None => (
                                                    None,
                                                    None,
                                                    builder.ins().load(types::I64, MemFlags::trusted(), ctx_ptr, OFF_CONS_BYTES_LEN),
                                                    None,
                                                    builder.ins().iconst(types::I64, CONS_HANDLE_BIT as i64),
                                                ),
                                            };
                                        let byte_off = builder.ins().bxor(handle, cons_bit);
                                        let in_cons = builder.ins().icmp(IntCC::UnsignedLessThan, byte_off, cons_bytes_len);
                                        let ok_cons = builder.ins().band(is_cons, in_cons);
                                        let fallback_blk = builder.create_block();
                                        builder.set_cold_block(fallback_blk);
                                        builder.ins().brif(ok_cons, fast_blk, &[], fallback_blk, &[]);

                                        builder.switch_to_block(fast_blk);
                                        let cell_ptr = match cons_ptr_biased_hoisted {
                                            Some(cpb) => builder.ins().iadd(cpb, handle),
                                            None => {
                                                let cons_ptr = builder.ins().load(types::I64, MemFlags::trusted(), ctx_ptr, OFF_CONS_CELLS_PTR);
                                                builder.ins().iadd(cons_ptr, byte_off)
                                            }
                                        };
                                        let next_tag_b = builder.ins().icmp(IntCC::NotEqual, handle, cons_bit);
                                        let next_tag_i64 = builder.ins().uextend(types::I64, next_tag_b);
                                        let raw_head = builder.ins().load(types::I64, MemFlags::trusted(), cell_ptr, 0);
                                        let raw_tail = builder.ins().load(types::I64, MemFlags::trusted(), cell_ptr, 8);
                                        let fast_vals = vec![
                                            unpack_slot_from_i64(&mut builder, next_tag_i64, dest_layout.slots[0]),
                                            unpack_slot_from_i64(&mut builder, raw_head, dest_layout.slots[1]),
                                            unpack_slot_from_i64(&mut builder, raw_tail, dest_layout.slots[2]),
                                        ];
                                        builder.ins().jump(done_blk, &fast_vals);

                                        builder.switch_to_block(fallback_blk);
                                        let pure_len = pure_len_hoisted.unwrap_or_else(|| {
                                            builder.ins().load(types::I64, MemFlags::trusted(), ctx_ptr, OFF_HEAP_PURE_PREFIX)
                                        });
                                        let in_pure = builder.ins().icmp(IntCC::UnsignedLessThan, handle, pure_len);
                                        let ok_pure = builder.ins().band(is_cons, in_pure);
                                        let pure_blk = builder.create_block();
                                        builder.set_cold_block(pure_blk);
                                        builder.ins().brif(ok_pure, pure_blk, &[], slow_blk, &[]);
                                        builder.switch_to_block(pure_blk);
                                        let data_ptr = data_ptr_hoisted.unwrap_or_else(|| {
                                            builder.ins().load(types::I64, MemFlags::trusted(), ctx_ptr, OFF_HEAP_INLINE_PTR)
                                        });
                                        let pure_off = builder.ins().ishl_imm(handle, 5);
                                        let pure_ptr = builder.ins().iadd(data_ptr, pure_off);
                                        let mut pure_vals = Vec::with_capacity(n_slots);
                                        for (i, &ty) in dest_layout.slots.iter().enumerate() {
                                            let raw = builder.ins().load(types::I64, MemFlags::trusted(), pure_ptr, (i as i32) * 8);
                                            pure_vals.push(unpack_slot_from_i64(&mut builder, raw, ty));
                                        }
                                        builder.ins().jump(done_blk, &pure_vals);
                                    } else {
                                        let (pure_len, data_ptr_hoisted) = match hoisted_heap_view {
                                            Some((p, d, _, _, _)) => (p, Some(d)),
                                            None => (
                                                builder.ins().load(types::I64, MemFlags::trusted(), ctx_ptr, OFF_HEAP_PURE_PREFIX),
                                                None,
                                            ),
                                        };
                                        let in_pure = builder.ins().icmp(IntCC::UnsignedLessThan, handle, pure_len);
                                        let ok = builder.ins().band(is_cons, in_pure);
                                        builder.ins().brif(ok, fast_blk, &[], slow_blk, &[]);
                                        builder.switch_to_block(fast_blk);
                                        let data_ptr = data_ptr_hoisted.unwrap_or_else(|| {
                                            builder.ins().load(types::I64, MemFlags::trusted(), ctx_ptr, OFF_HEAP_INLINE_PTR)
                                        });
                                        let byte_off = builder.ins().ishl_imm(handle, 5);
                                        let cell_ptr = builder.ins().iadd(data_ptr, byte_off);
                                        let mut fast_vals = Vec::with_capacity(n_slots);
                                        for (i, &ty) in dest_layout.slots.iter().enumerate() {
                                            let raw = builder.ins().load(types::I64, MemFlags::trusted(), cell_ptr, (i as i32) * 8);
                                            fast_vals.push(unpack_slot_from_i64(&mut builder, raw, ty));
                                        }
                                        builder.ins().jump(done_blk, &fast_vals);
                                    }
                                    builder.switch_to_block(slow_blk);
                                    let call = call_function(&mut builder, fuel, ctx_ptr, next_rem, callee_refs[name], args, &regs);
                                    let res: Vec<ClifVal> = builder.inst_results(call).to_vec();
                                    let st = call_fault(&mut builder, res[0]);
                                    let failed = builder.ins().icmp_imm(IntCC::NotEqual, st, 0);
                                    let slow_ok = builder.create_block();
                                    builder.set_cold_block(slow_ok);
                                    builder.ins().brif(failed, op_fault_block, &[st], slow_ok, &[]);
                                    builder.switch_to_block(slow_ok);
                                    let mut slow_vals = Vec::with_capacity(n_slots);
                                    for (i, &ty) in dest_layout.slots.iter().enumerate() {
                                        let raw = load_slot(&mut builder, ctx_ptr, OFF_RET_SLOTS, (i as i32) * 8);
                                        slow_vals.push(unpack_slot_from_i64(&mut builder, raw, ty));
                                    }
                                    builder.ins().jump(done_blk, &slow_vals);
                                    builder.switch_to_block(done_blk);
                                    regs[dest.0] = builder.block_params(done_blk).to_vec();
                                    continue;
                                }
                            }
                            if (lf == "cons"
                                || lf.starts_with("cons<")
                                || lf.starts_with("cons__"))
                                && args.len() == 2
                            {
                                let dest_layout = ShapeLayout::of(&func.kinds[dest.0])
                                    .ok_or("unsupported list cons dest shape")?;
                                let tail_layout = ShapeLayout::of(&func.kinds[args[1].0])
                                    .ok_or("unsupported list cons tail shape")?;
                                let head_layout = ShapeLayout::of(&func.kinds[args[0].0])
                                    .ok_or("unsupported list cons head shape")?;
                                let head_vals = &regs[args[0].0];
                                if tail_layout.slots.len() <= 4
                                    && dest_layout.slots.len() == 2 + head_vals.len() + 1
                                    && dest_layout.slots[0] == types::I8
                                    && dest_layout.slots[1] == types::I64
                                {
                                    let dest_uses_host = shape_uses_host_heap(&func.kinds[dest.0], host_heap_ops.is_some());
                                    if let Some(ops) = host_heap_ops.as_deref_mut().filter(|_| dest_uses_host) {
                                        let pack_info = functions.get(name.as_str()).and_then(|callee_fn| {
                                            callee_fn.blocks.iter().flat_map(|b| &b.operations).find_map(|op| {
                                                if let Op::Call { name: cname, .. } = op {
                                                    if classify_heap_intrinsic(cname.as_str()) == Some(HeapIntrinsic::HeapPack) {
                                                        return super::host_heap::intern_fast_pack(ops, cname.as_str());
                                                    }
                                                }
                                                None
                                            })
                                        });
                                        if let Some((op_id, shape_id, fast_len, compact_tag)) = pack_info {
                                            let meta_base_const = super::host_heap::encode_meta(op_id, shape_id, false, compact_tag, 0) as i64;
                                            let cell_bytes = (fast_len as i64) * 8 + 16;
                                            let cur_len = builder.ins().load(types::I64, MemFlags::trusted(), ctx_ptr, OFF_HOST_CELLS_LEN);
                                            let cur_cap = builder.ins().load(types::I64, MemFlags::trusted(), ctx_ptr, OFF_HOST_CELLS_CAP);
                                            let has_cap = builder.ins().icmp(IntCC::UnsignedLessThan, cur_len, cur_cap);
                                            let live = builder.ins().load(types::I64, MemFlags::trusted(), ctx_ptr, OFF_LIVE_BYTES);
                                            let next_live = builder.ins().iadd_imm(live, cell_bytes);
                                            let limit = builder.ins().load(types::I64, MemFlags::trusted(), ctx_ptr, OFF_MEMORY_LIMIT);
                                            let has_mem = builder.ins().icmp(IntCC::UnsignedLessThanOrEqual, next_live, limit);
                                            let fast_ok = builder.ins().band(has_cap, has_mem);
                                            let fast_blk = builder.create_block();
                                            let slow_blk = builder.create_block();
                                            builder.set_cold_block(slow_blk);
                                            let done_blk = builder.create_block();
                                            for &ty in &dest_layout.slots {
                                                builder.append_block_param(done_blk, ty);
                                            }
                                            builder.ins().brif(fast_ok, fast_blk, &[], slow_blk, &[]);
                                            builder.switch_to_block(fast_blk);
                                            let cells_ptr = builder.ins().load(types::I64, MemFlags::trusted(), ctx_ptr, OFF_HOST_CELLS_PTR);
                                            let byte_off = builder.ins().ishl_imm(cur_len, 5);
                                            let cell_ptr = builder.ins().iadd(cells_ptr, byte_off);
                                            let meta_base = builder.ins().iconst(types::I64, meta_base_const);
                                            if compact_tag {
                                                let tag_packed = pack_slot_to_i64(&mut builder, regs[args[1].0][0], tail_layout.slots[0]);
                                                let tag_shifted = builder.ins().ishl_imm(tag_packed, 24);
                                                let meta_val = builder.ins().bor(meta_base, tag_shifted);
                                                builder.ins().store(MemFlags::trusted(), meta_val, cell_ptr, 0);
                                                for (i, (&val, &ty)) in regs[args[1].0][1..].iter().zip(tail_layout.slots[1..].iter()).enumerate() {
                                                    let packed = pack_slot_to_i64(&mut builder, val, ty);
                                                    builder.ins().store(MemFlags::trusted(), packed, cell_ptr, 8 + (i as i32) * 8);
                                                }
                                            } else {
                                                builder.ins().store(MemFlags::trusted(), meta_base, cell_ptr, 0);
                                                for (i, (&val, &ty)) in regs[args[1].0].iter().zip(tail_layout.slots.iter()).enumerate() {
                                                    let packed = pack_slot_to_i64(&mut builder, val, ty);
                                                    builder.ins().store(MemFlags::trusted(), packed, cell_ptr, 8 + (i as i32) * 8);
                                                }
                                            }
                                            let next_len = builder.ins().iadd_imm(cur_len, 1);
                                            builder.ins().store(MemFlags::trusted(), next_len, ctx_ptr, OFF_HOST_CELLS_LEN);
                                            builder.ins().store(MemFlags::trusted(), next_live, ctx_ptr, OFF_LIVE_BYTES);
                                            let mut fast_res = Vec::with_capacity(dest_layout.slots.len());
                                            fast_res.push(builder.ins().iconst(types::I8, 0));
                                            fast_res.push(builder.ins().iconst(types::I64, 1));
                                            for (&hv, &hty) in head_vals.iter().zip(head_layout.slots.iter()) {
                                                fast_res.push(pack_slot_to_i64(&mut builder, hv, hty));
                                            }
                                            fast_res.push(cur_len);
                                            builder.ins().jump(done_blk, &fast_res);
                                            builder.switch_to_block(slow_blk);
                                            let call = call_function(&mut builder, fuel, ctx_ptr, next_rem, callee_refs[name], args, &regs);
                                            let res: Vec<ClifVal> = builder.inst_results(call).to_vec();
                                            let st = call_fault(&mut builder, res[0]);
                                            let failed = builder.ins().icmp_imm(IntCC::NotEqual, st, 0);
                                            let slow_ok = builder.create_block();
                                            builder.set_cold_block(slow_ok);
                                            builder.ins().brif(failed, op_fault_block, &[st], slow_ok, &[]);
                                            builder.switch_to_block(slow_ok);
                                            let mut slow_vals = Vec::with_capacity(dest_layout.slots.len());
                                            for (i, &ty) in dest_layout.slots.iter().enumerate() {
                                                let raw = load_slot(&mut builder, ctx_ptr, OFF_RET_SLOTS, (i as i32) * 8);
                                                slow_vals.push(unpack_slot_from_i64(&mut builder, raw, ty));
                                            }
                                            builder.ins().jump(done_blk, &slow_vals);
                                            builder.switch_to_block(done_blk);
                                            regs[dest.0] = builder.block_params(done_blk).to_vec();
                                            continue;
                                        }
                                    } else {
                                        let handle = if tail_layout.slots.len() == 3 {
                                            let tail_tag = regs[args[1].0][0];
                                            let is_nil = builder.ins().icmp_imm(IntCC::Equal, tail_tag, 0);
                                            let cons_bit = builder.ins().iconst(types::I64, CONS_HANDLE_BIT as i64);
                                            let alloc_blk = builder.create_block();
                                            let fast_blk = builder.create_block();
                                            let slow_blk = builder.create_block();
                                            builder.set_cold_block(slow_blk);
                                            let done_blk = builder.create_block();
                                            builder.append_block_param(done_blk, types::I64);
                                            builder.ins().brif(is_nil, done_blk, &[cons_bit], alloc_blk, &[]);
                                            builder.switch_to_block(alloc_blk);
                                            let tail_head = pack_slot_to_i64(&mut builder, regs[args[1].0][1], tail_layout.slots[1]);
                                            let tail_tail = pack_slot_to_i64(&mut builder, regs[args[1].0][2], tail_layout.slots[2]);
                                            let cur_bytes = builder.ins().load(types::I64, MemFlags::trusted(), ctx_ptr, OFF_CONS_BYTES_LEN);
                                            let cap_bytes = builder.ins().load(types::I64, MemFlags::trusted(), ctx_ptr, OFF_CONS_BYTES_CAP);
                                            let has_cap = builder.ins().icmp(IntCC::UnsignedLessThan, cur_bytes, cap_bytes);
                                            builder.ins().brif(has_cap, fast_blk, &[], slow_blk, &[]);
                                            builder.switch_to_block(fast_blk);
                                            let cons_ptr = builder.ins().load(types::I64, MemFlags::trusted(), ctx_ptr, OFF_CONS_CELLS_PTR);
                                            let cell_ptr = builder.ins().iadd(cons_ptr, cur_bytes);
                                            builder.ins().store(MemFlags::trusted(), tail_head, cell_ptr, 0);
                                            builder.ins().store(MemFlags::trusted(), tail_tail, cell_ptr, 8);
                                            let next_bytes = builder.ins().iadd_imm(cur_bytes, 16);
                                            builder.ins().store(MemFlags::trusted(), next_bytes, ctx_ptr, OFF_CONS_BYTES_LEN);
                                            let fast_handle = builder.ins().bor(cur_bytes, cons_bit);
                                            builder.ins().jump(done_blk, &[fast_handle]);
                                            builder.switch_to_block(slow_blk);
                                            let call = helpers.call_cons_pack(&mut builder, &[ctx_ptr, tail_head, tail_tail]);
                                            let slow_handle = builder.inst_results(call)[0];
                                            let fault = builder.ins().load(types::I32, MemFlags::trusted(), ctx_ptr, OFF_FAULT);
                                            let has_fault = builder.ins().icmp_imm(IntCC::NotEqual, fault, 0);
                                            let fcode = builder.ins().ireduce(types::I8, fault);
                                            builder.ins().brif(has_fault, op_fault_block, &[fcode], done_blk, &[slow_handle]);
                                            builder.switch_to_block(done_blk);
                                            builder.block_params(done_blk)[0]
                                        } else {
                                            let cur_len = builder.ins().load(types::I64, MemFlags::trusted(), ctx_ptr, OFF_HEAP_CELLS_LEN);
                                            let pure_cap = builder.ins().load(types::I64, MemFlags::trusted(), ctx_ptr, OFF_HEAP_PURE_CAP);
                                            let has_cap = builder.ins().icmp(IntCC::UnsignedLessThan, cur_len, pure_cap);
                                            let fast_blk = builder.create_block();
                                            let slow_blk = builder.create_block();
                                            builder.set_cold_block(slow_blk);
                                            let done_blk = builder.create_block();
                                            builder.append_block_param(done_blk, types::I64);
                                            builder.ins().brif(has_cap, fast_blk, &[], slow_blk, &[]);
                                            builder.switch_to_block(fast_blk);
                                            let data_ptr = builder.ins().load(types::I64, MemFlags::trusted(), ctx_ptr, OFF_HEAP_INLINE_PTR);
                                            let byte_off = builder.ins().ishl_imm(cur_len, 5);
                                            let cell_ptr = builder.ins().iadd(data_ptr, byte_off);
                                            for (i, (&val, &ty)) in regs[args[1].0].iter().zip(tail_layout.slots.iter()).enumerate() {
                                                let packed = pack_slot_to_i64(&mut builder, val, ty);
                                                builder.ins().store(MemFlags::trusted(), packed, cell_ptr, (i as i32) * 8);
                                            }
                                            let next_len = builder.ins().iadd_imm(cur_len, 1);
                                            builder.ins().store(MemFlags::trusted(), next_len, ctx_ptr, OFF_HEAP_CELLS_LEN);
                                            builder.ins().store(MemFlags::trusted(), next_len, ctx_ptr, OFF_HEAP_PURE_PREFIX);
                                            builder.ins().jump(done_blk, &[cur_len]);
                                            builder.switch_to_block(slow_blk);
                                            store_slots(&mut builder, ctx_ptr, OFF_VEC_TMP, &regs[args[1].0], &tail_layout.slots);
                                            let n_slots = builder.ins().iconst(types::I32, tail_layout.slots.len() as i64);
                                            let owned_flag = builder.ins().iconst(types::I8, 0);
                                            let call = helpers.call_heap_pack(&mut builder, &[ctx_ptr, n_slots, owned_flag]);
                                            let slow_handle = builder.inst_results(call)[0];
                                            let fault = builder.ins().load(types::I32, MemFlags::trusted(), ctx_ptr, OFF_FAULT);
                                            let has_fault = builder.ins().icmp_imm(IntCC::NotEqual, fault, 0);
                                            let fcode = builder.ins().ireduce(types::I8, fault);
                                            builder.ins().brif(has_fault, op_fault_block, &[fcode], done_blk, &[slow_handle]);
                                            builder.switch_to_block(done_blk);
                                            builder.block_params(done_blk)[0]
                                        };
                                        let mut res_vals = Vec::with_capacity(dest_layout.slots.len());
                                        res_vals.push(builder.ins().iconst(types::I8, 0));
                                        res_vals.push(builder.ins().iconst(types::I64, 1));
                                        for (&hv, &hty) in head_vals.iter().zip(head_layout.slots.iter()) {
                                            res_vals.push(pack_slot_to_i64(&mut builder, hv, hty));
                                        }
                                        res_vals.push(handle);
                                        regs[dest.0] = res_vals;
                                        const_tags[dest.0] = Some(0);
                                        continue;
                                    }
                                }
                            }
                        }
                    }
                    if let Some(leaf) = functions.get(name.as_str()) {
                        if let Some(cost) = inline_leaf_cost(leaf, functions).filter(|&cost| cost <= inline_budget) {
                            inline_budget -= cost;
                            let is_ephemeral_packed = ephemeral_packed_regs.contains(dest);
                            let alloc_free = leaf_is_alloc_free(leaf, functions) || is_ephemeral_packed;
                            admit_inline_frame(&mut builder, ctx_ptr, next_rem, op_fault_block, leaf,
                                previous_leaf, alloc_free.then_some(cached_inline_frame).flatten());
                            let bytes = super::logical_frame_bytes(leaf);
                            if alloc_free {
                                admitted_leaf_bytes = Some(bytes.max(previous_leaf.unwrap_or(0)));
                            }
                            let mut packed_slot: Option<(ClifVal, usize)> = None;
                            regs[dest.0] = emit_inline_leaf(
                                &mut builder, leaf, args, &regs, &const_ints,
                                &u64_ranges, &entry_bin_hdrs, &ephemeral_packed_bins, functions,
                                next_rem, &mut next_inline_var, is_ephemeral_packed.then_some(&mut packed_slot),
                                ctx_ptr, op_fault_block, &mut helpers, host_calls, const_texts, const_bytes, clone_shapes,
                            )?;
                            if let Some(packed_info) = packed_slot {
                                ephemeral_packed_bins.insert(*dest, packed_info);
                            }
                            continue;
                        }
                    }
                    let heap_kind = classify_heap_intrinsic(name);
                    if let Some(kind) = heap_kind.filter(|_| !func_uses_host_carrier) {
                        let dest_layout = ShapeLayout::of(&func.kinds[dest.0])
                            .ok_or("unsupported heap intrinsic dest shape")?;
                        match kind {
                            HeapIntrinsic::HeapPack | HeapIntrinsic::OwnedPack => {
                                let arg_reg = args[0];
                                let arg_layout = ShapeLayout::of(&func.kinds[arg_reg.0])
                                    .ok_or("unsupported heap pack arg shape")?;
                                let is_owned_imm = i64::from(kind == HeapIntrinsic::OwnedPack);
                                let handle = if arg_layout.slots.len() <= 4 {
                                    let cur_len = builder.ins().load(types::I64, MemFlags::trusted(), ctx_ptr, OFF_HEAP_CELLS_LEN);
                                    let cur_cap = builder.ins().load(types::I64, MemFlags::trusted(), ctx_ptr, OFF_HEAP_CELLS_CAP);
                                    let has_cap = builder.ins().icmp(IntCC::UnsignedLessThan, cur_len, cur_cap);
                                    let live = builder.ins().load(types::I64, MemFlags::trusted(), ctx_ptr, OFF_LIVE_BYTES);
                                    let next_live = builder.ins().iadd_imm(live, 33);
                                    let limit = builder.ins().load(types::I64, MemFlags::trusted(), ctx_ptr, OFF_MEMORY_LIMIT);
                                    let has_mem = builder.ins().icmp(IntCC::UnsignedLessThanOrEqual, next_live, limit);
                                    let fast_ok = builder.ins().band(has_cap, has_mem);
                                    let fast_blk = builder.create_block();
                                    let slow_blk = builder.create_block();
                                    builder.set_cold_block(slow_blk);
                                    let done_blk = builder.create_block();
                                    builder.append_block_param(done_blk, types::I64);
                                    builder.ins().brif(fast_ok, fast_blk, &[], slow_blk, &[]);
                                    builder.switch_to_block(fast_blk);
                                    let data_ptr = builder.ins().load(types::I64, MemFlags::trusted(), ctx_ptr, OFF_HEAP_INLINE_PTR);
                                    let byte_off = builder.ins().ishl_imm(cur_len, 5);
                                    let cell_ptr = builder.ins().iadd(data_ptr, byte_off);
                                    for (i, (&val, &ty)) in regs[arg_reg.0].iter().zip(arg_layout.slots.iter()).enumerate() {
                                        let packed = pack_slot_to_i64(&mut builder, val, ty);
                                        builder.ins().store(MemFlags::trusted(), packed, cell_ptr, (i as i32) * 8);
                                    }
                                    let meta_ptr = builder.ins().load(types::I64, MemFlags::trusted(), ctx_ptr, OFF_HEAP_META_PTR);
                                    let meta_addr = builder.ins().iadd(meta_ptr, cur_len);
                                    let meta_val = builder.ins().iconst(types::I8, is_owned_imm);
                                    builder.ins().store(MemFlags::trusted(), meta_val, meta_addr, 0);
                                    let next_len = builder.ins().iadd_imm(cur_len, 1);
                                    builder.ins().store(MemFlags::trusted(), next_len, ctx_ptr, OFF_HEAP_CELLS_LEN);
                                    if is_owned_imm != 0 {
                                        let zero_u64 = builder.ins().iconst(types::I64, 0);
                                        builder.ins().store(MemFlags::trusted(), zero_u64, ctx_ptr, OFF_HEAP_PURE_CAP);
                                    } else {
                                        let pure_p = builder.ins().load(types::I64, MemFlags::trusted(), ctx_ptr, OFF_HEAP_PURE_PREFIX);
                                        let was_p = builder.ins().icmp(IntCC::Equal, pure_p, cur_len);
                                        let next_p = builder.ins().select(was_p, next_len, pure_p);
                                        builder.ins().store(MemFlags::trusted(), next_p, ctx_ptr, OFF_HEAP_PURE_PREFIX);
                                    }
                                    builder.ins().store(MemFlags::trusted(), next_live, ctx_ptr, OFF_LIVE_BYTES);
                                    let pure_base = builder.ins().load(types::I64, MemFlags::trusted(), ctx_ptr, OFF_HEAP_PURE_BASE_LEN);
                                    let next_base = builder.ins().iadd_imm(pure_base, 1);
                                    builder.ins().store(MemFlags::trusted(), next_base, ctx_ptr, OFF_HEAP_PURE_BASE_LEN);
                                    builder.ins().jump(done_blk, &[cur_len]);
                                    builder.switch_to_block(slow_blk);
                                    store_slots(&mut builder, ctx_ptr, OFF_VEC_TMP, &regs[arg_reg.0], &arg_layout.slots);
                                    let n_slots = builder.ins().iconst(types::I32, arg_layout.slots.len() as i64);
                                    let owned_flag = builder.ins().iconst(types::I8, is_owned_imm);
                                    let call = helpers.call_heap_pack(&mut builder, &[ctx_ptr, n_slots, owned_flag]);
                                    let slow_h = builder.inst_results(call)[0];
                                    let fault = builder.ins().load(types::I32, MemFlags::trusted(), ctx_ptr, OFF_FAULT);
                                    let has_fault = builder.ins().icmp_imm(IntCC::NotEqual, fault, 0);
                                    let fcode = builder.ins().ireduce(types::I8, fault);
                                    builder.ins().brif(has_fault, op_fault_block, &[fcode], done_blk, &[slow_h]);
                                    builder.switch_to_block(done_blk);
                                    builder.block_params(done_blk)[0]
                                } else {
                                    store_slots(&mut builder, ctx_ptr, OFF_VEC_TMP, &regs[arg_reg.0], &arg_layout.slots);
                                    let n_slots = builder.ins().iconst(types::I32, arg_layout.slots.len() as i64);
                                    let owned_flag = builder.ins().iconst(types::I8, is_owned_imm);
                                    let call = helpers.call_heap_pack(&mut builder, &[ctx_ptr, n_slots, owned_flag]);
                                    let h = builder.inst_results(call)[0];
                                    let fault = builder.ins().load(types::I32, MemFlags::trusted(), ctx_ptr, OFF_FAULT);
                                    let has_fault = builder.ins().icmp_imm(IntCC::NotEqual, fault, 0);
                                    let cont = builder.create_block();
                                    let fcode = builder.ins().ireduce(types::I8, fault);
                                    builder.ins().brif(has_fault, op_fault_block, &[fcode], cont, &[]);
                                    builder.switch_to_block(cont);
                                    h
                                };
                                let mut res_vals = Vec::with_capacity(dest_layout.slots.len());
                                res_vals.push(builder.ins().iconst(types::I8, 0));
                                res_vals.push(handle);
                                while res_vals.len() < dest_layout.slots.len() {
                                    res_vals.push(builder.ins().iconst(types::I64, 0));
                                }
                                regs[dest.0] = res_vals;
                            }
                            HeapIntrinsic::HeapUnpack | HeapIntrinsic::OwnedUnpack => {
                                let handle = regs[args[0].0][0];
                                let expect_owned_imm = i64::from(kind == HeapIntrinsic::OwnedUnpack);
                                let elide_hc = kind == HeapIntrinsic::HeapUnpack
                                    && (dead_ok_results[dest.0] || elided_clones.contains(dest));
                                let clone_id = match &func.kinds[dest.0] {
                                    ValueShape::Result(ok, _) if !elide_hc && needs_deep_clone(ok) => {
                                        intern_clone_shape(clone_shapes, ok)
                                    }
                                    _ => u32::MAX,
                                };
                                let payload_slots = dest_layout.slots.len().saturating_sub(1);
                                if clone_id == u32::MAX && payload_slots <= 4 {
                                    let cur_len = builder.ins().load(types::I64, MemFlags::trusted(), ctx_ptr, OFF_HEAP_CELLS_LEN);
                                    let in_bounds = builder.ins().icmp(IntCC::UnsignedLessThan, handle, cur_len);
                                    let check_pure = builder.create_block();
                                    let check_meta = builder.create_block();
                                    let fast_blk = builder.create_block();
                                    let slow_blk = builder.create_block();
                                    builder.set_cold_block(slow_blk);
                                    let done_blk = builder.create_block();
                                    builder.append_block_param(done_blk, types::I8);
                                    for _ in 0..payload_slots {
                                        builder.append_block_param(done_blk, types::I64);
                                    }
                                    builder.ins().brif(in_bounds, check_pure, &[], slow_blk, &[]);
                                    builder.switch_to_block(check_pure);
                                    let pure_prefix = builder.ins().load(types::I64, MemFlags::trusted(), ctx_ptr, OFF_HEAP_PURE_PREFIX);
                                    let is_pure = builder.ins().icmp(IntCC::UnsignedLessThan, handle, pure_prefix);
                                    if expect_owned_imm == 0 {
                                        // Pure-inline heap cells omit per-cell meta stores and are unconditionally META_INLINE_HEAP (0).
                                        builder.ins().brif(is_pure, fast_blk, &[], check_meta, &[]);
                                    } else {
                                        // Pure-inline heap cells are never Owned; bail to slow_blk without reading uninit/stale meta.
                                        builder.ins().brif(is_pure, slow_blk, &[], check_meta, &[]);
                                    }
                                    builder.switch_to_block(check_meta);
                                    let meta_ptr = builder.ins().load(types::I64, MemFlags::trusted(), ctx_ptr, OFF_HEAP_META_PTR);
                                    let meta_addr = builder.ins().iadd(meta_ptr, handle);
                                    let meta = builder.ins().load(types::I8, MemFlags::trusted(), meta_addr, 0);
                                    let meta_ok = builder.ins().icmp_imm(IntCC::Equal, meta, expect_owned_imm);
                                    builder.ins().brif(meta_ok, fast_blk, &[], slow_blk, &[]);
                                    builder.switch_to_block(fast_blk);
                                    let data_ptr = builder.ins().load(types::I64, MemFlags::trusted(), ctx_ptr, OFF_HEAP_INLINE_PTR);
                                    let byte_off = builder.ins().ishl_imm(handle, 5);
                                    let cell_ptr = builder.ins().iadd(data_ptr, byte_off);
                                    let mut fast_vals = Vec::with_capacity(1 + payload_slots);
                                    fast_vals.push(builder.ins().iconst(types::I8, 0));
                                    for i in 0..payload_slots {
                                        fast_vals.push(builder.ins().load(types::I64, MemFlags::trusted(), cell_ptr, (i as i32) * 8));
                                    }
                                    builder.ins().jump(done_blk, &fast_vals);
                                    builder.switch_to_block(slow_blk);
                                    let owned_flag = builder.ins().iconst(types::I8, expect_owned_imm);
                                    let clone_id_val = builder.ins().iconst(types::I32, i64::from(clone_id));
                                    let call = helpers.call_heap_unpack(&mut builder, &[ctx_ptr, handle, owned_flag, clone_id_val]);
                                    let tag = builder.inst_results(call)[0];
                                    let mut slow_vals = Vec::with_capacity(1 + payload_slots);
                                    slow_vals.push(tag);
                                    for i in 0..payload_slots {
                                        slow_vals.push(load_slot(&mut builder, ctx_ptr, OFF_VEC_TMP, (i as i32) * 8));
                                    }
                                    builder.ins().jump(done_blk, &slow_vals);
                                    builder.switch_to_block(done_blk);
                                    regs[dest.0] = builder.block_params(done_blk).to_vec();
                                } else {
                                    let owned_flag = builder.ins().iconst(types::I8, expect_owned_imm);
                                    let clone_id_val = builder.ins().iconst(types::I32, i64::from(clone_id));
                                    let call = helpers.call_heap_unpack(&mut builder,
                                        &[ctx_ptr, handle, owned_flag, clone_id_val],
                                    );
                                    let tag = builder.inst_results(call)[0];
                                    if clone_id != u32::MAX {
                                        super::ops::check_ctx_fault(&mut builder, ctx_ptr, op_fault_block);
                                    }
                                    let mut res_vals = Vec::with_capacity(dest_layout.slots.len());
                                    res_vals.push(tag);
                                    for i in 0..payload_slots {
                                        let raw = load_slot(&mut builder, ctx_ptr, OFF_VEC_TMP, (i as i32) * 8);
                                        res_vals.push(raw);
                                    }
                                    regs[dest.0] = res_vals;
                                }
                            }
                        }
                        continue;
                    }
                    if let (Some(hk), Some(ops)) = (heap_kind, host_heap_ops.as_deref_mut()) {
                        if args.len() == 1 {
                            if let Some((op_id, shape_id, is_pack)) = super::host_heap::intern_std_term_op(ops, name) {
                                let dest_layout = ShapeLayout::of(&func.kinds[dest.0])
                                    .ok_or("unsupported std term heap op dest shape")?;
                                if is_pack && regs[args[0].0].len() == 3 && dest_layout.slots.len() >= 2 {
                                    let arg_vals = &regs[args[0].0];
                                    let ty0 = builder.func.dfg.value_type(arg_vals[0]); let tag = pack_slot_to_i64(&mut builder, arg_vals[0], ty0);
                                    let ty1 = builder.func.dfg.value_type(arg_vals[1]); let w0 = pack_slot_to_i64(&mut builder, arg_vals[1], ty1);
                                    let ty2 = builder.func.dfg.value_type(arg_vals[2]); let w1 = pack_slot_to_i64(&mut builder, arg_vals[2], ty2);
                                    let sid = builder.ins().iconst(types::I32, i64::from(shape_id));
                                    let call = helpers.call_term_box_fast(&mut builder, &[ctx_ptr, sid, tag, w0, w1]);
                                    let h = builder.inst_results(call)[0];
                                    let failed = builder.ins().icmp_imm(IntCC::Equal, h, -1);
                                    let fault_tramp = builder.create_block();
                                    builder.set_cold_block(fault_tramp);
                                    let ok_blk = builder.create_block();
                                    builder.ins().brif(failed, fault_tramp, &[], ok_blk, &[]);
                                    builder.switch_to_block(fault_tramp);
                                    let raw_f = builder.ins().load(types::I32, MemFlags::trusted(), ctx_ptr, OFF_FAULT);
                                    let f8 = builder.ins().ireduce(types::I8, raw_f);
                                    builder.ins().jump(op_fault_block, &[f8]);
                                    builder.switch_to_block(ok_blk);
                                    let mut res_vals = Vec::with_capacity(dest_layout.slots.len());
                                    let z0 = builder.ins().iconst(types::I64, 0); res_vals.push(unpack_slot_from_i64(&mut builder, z0, dest_layout.slots[0]));
                                    res_vals.push(unpack_slot_from_i64(&mut builder, h, dest_layout.slots[1]));
                                    for &ty in &dest_layout.slots[2..] {
                                        let zpad = builder.ins().iconst(types::I64, 0); res_vals.push(unpack_slot_from_i64(&mut builder, zpad, ty));
                                    }
                                    regs[dest.0] = res_vals;
                                    const_tags[dest.0] = Some(0);
                                    continue;
                                } else if !is_pack && regs[args[0].0].len() == 1 && dest_layout.slots.len() == 4 {
                                    let elide = dead_ok_results[dest.0] || elided_clones.contains(dest);
                                    regs[dest.0] = emit_inline_term_unbox(
                                        &mut builder,
                                        &mut helpers,
                                        ctx_ptr,
                                        op_fault_block,
                                        op_id,
                                        shape_id,
                                        regs[args[0].0][0],
                                        elide,
                                        &dest_layout.slots,
                                    );
                                    continue;
                                }
                            }
                            if hk == HeapIntrinsic::HeapUnpack {
                                if let Some((op_id, shape_id, fast_len, compact_tag, needs_clone)) =
                                    super::host_heap::intern_fast_unpack_any(ops, name)
                                {
                                    let elide = !needs_clone || dead_ok_results[dest.0] || elided_clones.contains(dest);
                                    let dest_layout = ShapeLayout::of(&func.kinds[dest.0])
                                        .ok_or("unsupported fast host unpack dest shape")?;
                                    let n_payload = fast_len as usize;
                                    if elide && regs[args[0].0].len() == 1 && dest_layout.slots.len() == 1 + n_payload {
                                        let h_raw = regs[args[0].0][0];
                                        let h_ty = builder.func.dfg.value_type(h_raw); let handle = pack_slot_to_i64(&mut builder, h_raw, h_ty);
                                        let expected_low = super::host_heap::expected_meta_low(shape_id, false, compact_tag) as i64;
                                        let (cur_len, cells_ptr_hoisted) = match hoisted_host_heap_view {
                                            Some((l, p)) => (l, Some(p)),
                                            None => (
                                                builder.ins().load(types::I64, MemFlags::trusted(), ctx_ptr, OFF_HOST_CELLS_LEN),
                                                None,
                                            ),
                                        };
                                        let check_meta = builder.create_block();
                                        let fast_blk = builder.create_block();
                                        let slow_blk = builder.create_block();
                                        builder.set_cold_block(slow_blk);
                                        let done_blk = builder.create_block();
                                        for &ty in &dest_layout.slots {
                                            builder.append_block_param(done_blk, ty);
                                        }
                                        let in_bounds = builder.ins().icmp(IntCC::UnsignedLessThan, handle, cur_len);
                                        builder.ins().brif(in_bounds, check_meta, &[], slow_blk, &[]);

                                        builder.switch_to_block(check_meta);
                                        let cells_ptr = cells_ptr_hoisted.unwrap_or_else(|| {
                                            builder.ins().load(types::I64, MemFlags::trusted(), ctx_ptr, OFF_HOST_CELLS_PTR)
                                        });
                                        let byte_off = builder.ins().ishl_imm(handle, 5);
                                        let cell_ptr = builder.ins().iadd(cells_ptr, byte_off);
                                        let low = builder.ins().uload32(MemFlags::trusted(), cell_ptr, 0);
                                        let meta_key = if compact_tag {
                                            builder.ins().band_imm(low, 0x00FF_FFFF)
                                        } else {
                                            low
                                        };
                                        let is_fast = builder.ins().icmp_imm(IntCC::Equal, meta_key, expected_low);
                                        builder.ins().brif(is_fast, fast_blk, &[], slow_blk, &[]);

                                        builder.switch_to_block(fast_blk);
                                        let mut fast_vals = Vec::with_capacity(dest_layout.slots.len());
                                        let zero64 = builder.ins().iconst(types::I64, 0);
                                        fast_vals.push(unpack_slot_from_i64(&mut builder, zero64, dest_layout.slots[0]));
                                        if compact_tag {
                                            let tag_raw = builder.ins().ushr_imm(low, 24);
                                            fast_vals.push(unpack_slot_from_i64(&mut builder, tag_raw, dest_layout.slots[1]));
                                            for (i, &ty) in dest_layout.slots[2..].iter().enumerate() {
                                                let raw = builder.ins().load(types::I64, MemFlags::trusted(), cell_ptr, 8 + (i as i32) * 8);
                                                fast_vals.push(unpack_slot_from_i64(&mut builder, raw, ty));
                                            }
                                        } else {
                                            for (i, &ty) in dest_layout.slots[1..].iter().enumerate() {
                                                let raw = builder.ins().load(types::I64, MemFlags::trusted(), cell_ptr, 8 + (i as i32) * 8);
                                                fast_vals.push(unpack_slot_from_i64(&mut builder, raw, ty));
                                            }
                                        }
                                        builder.ins().jump(done_blk, &fast_vals);

                                        builder.switch_to_block(slow_blk);
                                        store_slot(&mut builder, ctx_ptr, OFF_ARG_SLOTS, 0, handle);
                                        let op_c = builder.ins().iconst(types::I32, i64::from(op_id));
                                        let call = helpers.call_host_heap(&mut builder, &[ctx_ptr, op_c]);
                                        let st_raw = builder.inst_results(call)[0]; let st = call_fault(&mut builder, st_raw);
                                        let failed = builder.ins().icmp_imm(IntCC::NotEqual, st, 0);
                                        let slow_ok = builder.create_block();
                                        builder.set_cold_block(slow_ok);
                                        builder.ins().brif(failed, op_fault_block, &[st], slow_ok, &[]);
                                        builder.switch_to_block(slow_ok);
                                        let mut slow_vals = Vec::with_capacity(dest_layout.slots.len());
                                        for (i, &ty) in dest_layout.slots.iter().enumerate() {
                                            let raw = load_slot(&mut builder, ctx_ptr, OFF_RET_SLOTS, (i as i32) * 8);
                                            slow_vals.push(unpack_slot_from_i64(&mut builder, raw, ty));
                                        }
                                        builder.ins().jump(done_blk, &slow_vals);

                                        builder.switch_to_block(done_blk);
                                        regs[dest.0] = builder.block_params(done_blk).to_vec();
                                        continue;
                                    }
                                }
                            }
                        }
                    }
                    let host_op = if let (Some(_), Some(ops)) = (heap_kind, host_heap_ops.as_deref_mut()) {
                        let id = super::host_heap::intern(ops, name)?;
                        Some(super::codecs::Codec::HostHeap(id))
                    } else {
                        super::codecs::operation(name)
                    };
                    let call = match host_op {
                        Some(super::codecs::Codec::HostHeap(id)) => {
                            let [arg] = args.as_slice() else { return Err("invalid heap intrinsic arity".into()) };
                            for (index, &value) in regs[arg.0].iter().enumerate() {
                                let ty = builder.func.dfg.value_type(value);
                                let raw = pack_slot_to_i64(&mut builder, value, ty);
                                store_slot(&mut builder, ctx_ptr, OFF_ARG_SLOTS, index as i32 * 8, raw);
                            }
                            let op = builder.ins().iconst(types::I32, i64::from(id));
                            helpers.call_host_heap(&mut builder, &[ctx_ptr, op])
                        }
                        Some(super::codecs::Codec::Unary(id)) => {
                            let [arg] = args.as_slice() else { return Err("invalid codec arity".into()) };
                            let op = builder.ins().iconst(types::I32, i64::from(id));
                            helpers.call_codec(&mut builder, &[ctx_ptr, op, regs[arg.0][0]])
                        }
                        Some(super::codecs::Codec::Value(
                            celc_parser::value_builtins::ValueBuiltin::BinaryPackU64
                            | celc_parser::value_builtins::ValueBuiltin::BinaryPackI64,
                        )) => {
                            if ephemeral_pack_u64.contains_key(&dest.0) || fused_const_bin_skips.contains(&dest.0) {
                                let zero = builder.ins().iconst(types::I64, 0);
                                regs[dest.0] = vec![zero];
                                continue;
                            }
                            let word = regs[args[0].0][0];
                            let little_raw = regs[args[1].0][0];
                            let little = if builder.func.dfg.value_type(little_raw) == types::I8 {
                                little_raw
                            } else {
                                builder.ins().ireduce(types::I8, little_raw)
                            };
                            let call = if let Some(&slot_idx) = scratch_pack_u64.get(&dest.0) {
                                let sidx = builder.ins().iconst(types::I8, i64::from(slot_idx));
                                helpers.call_binary_pack_u64_scratch(&mut builder, &[ctx_ptr, sidx, word, little])
                            } else {
                                helpers.call_binary_pack_u64(&mut builder, &[ctx_ptr, word, little])
                            };
                            let handle = builder.inst_results(call)[0];
                            super::ops::check_ctx_fault(&mut builder, ctx_ptr, op_fault_block);
                            regs[dest.0] = vec![handle];
                            continue;
                        }
                        Some(super::codecs::Codec::Value(
                            celc_parser::value_builtins::ValueBuiltin::BinaryUnpackU64,
                        )) => {
                            if let Some(&bin_r) = fused_unpack_map.get(&dest.0) {
                                if let Some(&actual_len) = fused_get_actual_len.get(&bin_r) {
                                    let not_8 = builder.ins().icmp_imm(IntCC::NotEqual, actual_len, 8);
                                    super::ops::trap_if(&mut builder, not_8, op_fault_block, super::FAULT_INVALID_VALUE);
                                    let val = *fused_get_unpacked_val
                                        .get(&bin_r)
                                        .unwrap_or(&regs[args[0].0][0]);
                                    regs[dest.0] = vec![val];
                                    continue;
                                }
                            }
                            if let Some(&group_idx) = fused_walk.unpack_map.get(&dest.0) {
                                let actual_len = builder.use_var(walk_len_vars[group_idx]);
                                let not_8 = builder.ins().icmp_imm(IntCC::NotEqual, actual_len, 8);
                                super::ops::trap_if(&mut builder, not_8, op_fault_block, super::FAULT_INVALID_VALUE);
                                let val = regs[args[0].0][0];
                                regs[dest.0] = vec![val];
                                continue;
                            }
                            let handle = regs[args[0].0][0];
                            let little_raw = regs[args[1].0][0];
                            let hdrs = builder.ins().load(types::I64, MemFlags::trusted(), ctx_ptr, OFF_BINARY_HEADERS_PTR);
                            let off = builder.ins().ishl_imm(handle, 4);
                            let hdr = builder.ins().iadd(hdrs, off);
                            let ptr = builder.ins().load(types::I64, MemFlags::trusted(), hdr, 0);
                            let len = builder.ins().load(types::I64, MemFlags::trusted(), hdr, 8);
                            let is_8 = builder.ins().icmp_imm(IntCC::Equal, len, 8);
                            let fast_blk = builder.create_block();
                            let slow_blk = builder.create_block();
                            builder.set_cold_block(slow_blk);
                            let done_blk = builder.create_block();
                            builder.append_block_param(done_blk, types::I64);
                            builder.ins().brif(is_8, fast_blk, &[], slow_blk, &[]);
                            builder.switch_to_block(fast_blk);
                            let raw = builder.ins().load(types::I64, MemFlags::new(), ptr, 0);
                            let swapped = builder.ins().bswap(raw);
                            let is_le = builder.ins().icmp_imm(IntCC::NotEqual, little_raw, 0);
                            let val = builder.ins().select(is_le, raw, swapped);
                            builder.ins().jump(done_blk, &[val]);
                            builder.switch_to_block(slow_blk);
                            for (index, arg) in args.iter().enumerate() {
                                let [value] = regs[arg.0].as_slice() else {
                                    return Err("unsupported value codec operand layout".into());
                                };
                                let ty = builder.func.dfg.value_type(*value);
                                let raw = pack_slot_to_i64(&mut builder, *value, ty);
                                store_slot(&mut builder, ctx_ptr, OFF_ARG_SLOTS, index as i32 * 8, raw);
                            }
                            let op_val = builder.ins().iconst(
                                types::I32,
                                i64::from(celc_parser::value_builtins::ValueBuiltin::BinaryUnpackU64 as u32),
                            );
                            let call = helpers.call_value_codec(&mut builder, &[ctx_ptr, op_val]);
                            let st_raw = builder.inst_results(call)[0];
                            let st = call_fault(&mut builder, st_raw);
                            let failed = builder.ins().icmp_imm(IntCC::NotEqual, st, 0);
                            let slow_ok = builder.create_block();
                            builder.set_cold_block(slow_ok);
                            builder.ins().brif(failed, op_fault_block, &[st], slow_ok, &[]);
                            builder.switch_to_block(slow_ok);
                            let slow_val = load_slot(&mut builder, ctx_ptr, OFF_RET_SLOTS, 0);
                            builder.ins().jump(done_blk, &[slow_val]);
                            builder.switch_to_block(done_blk);
                            regs[dest.0] = vec![builder.block_params(done_blk)[0]];
                            continue;
                        }
                        Some(super::codecs::Codec::Value(op)) => {
                            for (index, arg) in args.iter().enumerate() {
                                let [value] = regs[arg.0].as_slice() else {
                                    return Err("unsupported value codec operand layout".into());
                                };
                                let ty = builder.func.dfg.value_type(*value);
                                let raw = pack_slot_to_i64(&mut builder, *value, ty);
                                store_slot(&mut builder, ctx_ptr, OFF_ARG_SLOTS, index as i32 * 8, raw);
                            }
                            let op = builder.ins().iconst(types::I32, i64::from(op as u32));
                            helpers.call_value_codec(&mut builder, &[ctx_ptr, op])
                        }
                        None => {
                            let track_frame = reaches_bridge.contains(name.as_str());
                            if track_frame {
                                let push_id = super::host_call::intern_native_frame_push(host_calls, func, b_idx, op_idx)?;
                                let id_val = builder.ins().iconst(types::I32, i64::from(push_id));
                                helpers.call_host_call(&mut builder, &[ctx_ptr, id_val]);
                            }
                            if scalar_trees.contains(name.as_str()) {
                                start_scalar_tree(&mut builder, ctx_ptr, next_rem);
                            }
                            let inst = call_function(&mut builder, fuel, ctx_ptr, next_rem, callee_refs[name], args, &regs);
                            if track_frame {
                                let pop_id = super::host_call::intern_native_frame_pop(host_calls)?;
                                let id_val = builder.ins().iconst(types::I32, i64::from(pop_id));
                                helpers.call_host_call(&mut builder, &[ctx_ptr, id_val]);
                            }
                            inst
                        }
                    };
                    let res: Vec<ClifVal> = builder.inst_results(call).to_vec();
                    let st = call_fault(&mut builder, res[0]);
                    let failed = builder.ins().icmp_imm(IntCC::NotEqual, st, 0);
                    let cont = builder.create_block();
                    builder.ins().brif(failed, op_fault_block, &[st], cont, &[]);
                    builder.switch_to_block(cont);
                    let dest_layout = ShapeLayout::of(&func.kinds[dest.0])
                        .ok_or("unsupported call dest shape")?;
                    if builder.func.dfg.value_type(res[0]) == types::I16 {
                        let byte = builder.ins().ireduce(types::I8, res[0]);
                        regs[dest.0] = vec![byte, res[1]];
                    } else if res.len() == 2 && dest_layout.slots.len() == 1 && dest_layout.slots[0] == types::I64 {
                        regs[dest.0] = vec![res[1]];
                    } else {
                        let mut out_vals = Vec::with_capacity(dest_layout.slots.len());
                        for (i, ty) in dest_layout.slots.into_iter().enumerate() {
                            let raw = load_slot(&mut builder, ctx_ptr, OFF_RET_SLOTS, (i as i32) * 8);
                            out_vals.push(unpack_slot_from_i64(&mut builder, raw, ty));
                        }
                        regs[dest.0] = out_vals;
                    }
                }
                Op::CallUnit { name, args } => {
                    block_bin_hdrs.clear();
                    if name == celc_mir::nested::EXC_RAISE_INTRINSIC {
                        let cls = regs[args[0].0][0];
                        let rsn = regs[args[1].0][0];
                        helpers.call_exc_raise(&mut builder, &[ctx_ptr, cls, rsn]);
                        let code = builder.ins().iconst(types::I8, i64::from(FAULT_USER_RAISE));
                        let dead = builder.create_block();
                        builder.ins().jump(op_fault_block, &[code]);
                        builder.switch_to_block(dead);
                        continue;
                    }
                    if name == celc_mir::nested::EXC_RETHROW_INTRINSIC {
                        let code = builder.ins().iconst(types::I8, i64::from(FAULT_USER_RAISE));
                        let dead = builder.create_block();
                        builder.ins().jump(op_fault_block, &[code]);
                        builder.switch_to_block(dead);
                        continue;
                    }
                    if name == celc_mir::nested::EXC_RETHROW_SAVED_INTRINSIC {
                        let cls = regs[args[0].0][0];
                        let rsn = regs[args[1].0][0];
                        let tr_h = regs[args[2].0][0];
                        helpers.call_exc_restore_saved(&mut builder, &[ctx_ptr, cls, rsn, tr_h]);
                        let code = builder.ins().iconst(types::I8, i64::from(FAULT_USER_RAISE));
                        let dead = builder.create_block();
                        builder.ins().jump(op_fault_block, &[code]);
                        builder.switch_to_block(dead);
                        continue;
                    }
                    if let Some(pkind) = print_builtin_kind(name) {
                        let arg_reg = args[0];
                        let arg_layout = ShapeLayout::of(&func.kinds[arg_reg.0])
                            .ok_or("unsupported print arg shape")?;
                        let packed = pack_slot_to_i64(&mut builder, regs[arg_reg.0][0], arg_layout.slots[0]);
                        let kv = builder.ins().iconst(types::I8, i64::from(pkind));
                        helpers.call_print(&mut builder, &[ctx_ptr, kv, packed]);
                        let fault = builder.ins().load(types::I32, MemFlags::trusted(), ctx_ptr, OFF_FAULT);
                        let has_fault = builder.ins().icmp_imm(IntCC::NotEqual, fault, 0);
                        let cont = builder.create_block();
                        let fcode = builder.ins().ireduce(types::I8, fault);
                        builder.ins().brif(has_fault, op_fault_block, &[fcode], cont, &[]);
                        builder.switch_to_block(cont);
                        continue;
                    }
                    let callee = callee_refs[name];
                    let track_frame = reaches_bridge.contains(name.as_str());
                    if track_frame {
                        let push_id = super::host_call::intern_native_frame_push(host_calls, func, b_idx, op_idx)?;
                        let id_val = builder.ins().iconst(types::I32, i64::from(push_id));
                        helpers.call_host_call(&mut builder, &[ctx_ptr, id_val]);
                    }
                    if scalar_trees.contains(name.as_str()) {
                        start_scalar_tree(&mut builder, ctx_ptr, next_rem);
                    }
                    let call = call_function(&mut builder, fuel, ctx_ptr, next_rem, callee, args, &regs);
                    if track_frame {
                        let pop_id = super::host_call::intern_native_frame_pop(host_calls)?;
                        let id_val = builder.ins().iconst(types::I32, i64::from(pop_id));
                        helpers.call_host_call(&mut builder, &[ctx_ptr, id_val]);
                    }
                    let control = builder.inst_results(call)[0];
                    let st = call_fault(&mut builder, control);
                    let failed = builder.ins().icmp_imm(IntCC::NotEqual, st, 0);
                    let cont = builder.create_block();
                    builder.ins().brif(failed, op_fault_block, &[st], cont, &[]);
                    builder.switch_to_block(cont);
                }
                Op::Clone { dest, source } if elided_clones.contains(dest) || fused_unpack_clones.contains(&dest.0) || fused_walk.clones.contains(&dest.0) => {
                    const_ints[dest.0] = const_ints[source.0];
                    regs[dest.0] = regs[source.0].clone();
                    if let Some(&pair) = entry_bin_hdrs.get(source) {
                        entry_bin_hdrs.insert(*dest, pair);
                    }
                }
                Op::TextClone { dest, source } | Op::VecClone { dest, source }
                    if elided_clones.contains(dest) =>
                {
                    regs[dest.0] = regs[source.0].clone();
                }
                other => {
                    if let Op::Const { dest, value } = other {
                        match value {
                            celc_mir::sum_layout::Value::U64(v) => const_ints[dest.0] = Some(*v),
                            celc_mir::sum_layout::Value::I64(v) => const_ints[dest.0] = Some(*v as u64),
                            celc_mir::sum_layout::Value::Bool(b) => const_ints[dest.0] = Some(u64::from(*b)),
                            celc_mir::sum_layout::Value::Bytes(bytes)
                                if bytes.len() <= 8 && ephemeral_packed_regs.contains(dest) =>
                            {
                                let mut buf = [0u8; 8];
                                buf[..bytes.len()].copy_from_slice(bytes.as_slice());
                                let packed = builder.ins().iconst(types::I64, u64::from_le_bytes(buf) as i64);
                                ephemeral_packed_bins.insert(*dest, (packed, bytes.len()));
                                regs[dest.0] = vec![packed];
                                continue;
                            }
                            _ => {}
                        }
                    } else if let Op::Clone { dest, source } = other {
                        const_ints[dest.0] = const_ints[source.0];
                    }
                    if let Op::Slice { dest, source, start, end } = other {
                        if binary_slice_plan.ephemeral.contains(&(b_idx, op_idx)) {
                            let (src_ptr, src_len) = if let Some(&pair) = ephemeral_bin_slices.get(source) {
                                pair
                            } else if let Some(&pair) = entry_bin_hdrs.get(source) {
                                pair
                            } else if let Some(&pair) = block_bin_hdrs.get(source) {
                                pair
                            } else {
                                let hdr = super::ops::sequence_header(&mut builder, ctx_ptr, regs[source.0][0], super::OFF_BINARY_HEADERS_PTR);
                                let pty = builder.func.dfg.value_type(ctx_ptr);
                                let p = builder.ins().load(pty, MemFlags::trusted(), hdr, 0);
                                let l = builder.ins().load(types::I64, MemFlags::trusted(), hdr, 8);
                                block_bin_hdrs.insert(*source, (p, l));
                                (p, l)
                            };
                            let s_val = regs[start.0][0];
                            let e_val = regs[end.0][0];
                            if matches!(func.kinds[start.0], ValueShape::I64) {
                                let neg = builder.ins().icmp_imm(IntCC::SignedLessThan, s_val, 0);
                                super::ops::trap_if(&mut builder, neg, op_fault_block, super::FAULT_BOUNDS);
                            }
                            if matches!(func.kinds[end.0], ValueShape::I64) {
                                let neg = builder.ins().icmp_imm(IntCC::SignedLessThan, e_val, 0);
                                super::ops::trap_if(&mut builder, neg, op_fault_block, super::FAULT_BOUNDS);
                            }
                            let bad_order = builder.ins().icmp(IntCC::UnsignedGreaterThan, s_val, e_val);
                            let bad_end = builder.ins().icmp(IntCC::UnsignedGreaterThan, e_val, src_len);
                            let bad = builder.ins().bor(bad_order, bad_end);
                            super::ops::trap_if(&mut builder, bad, op_fault_block, super::FAULT_BOUNDS);
                            let sub_len = builder.ins().isub(e_val, s_val);
                            let sub_ptr = builder.ins().iadd(src_ptr, s_val);
                            ephemeral_bin_slices.insert(*dest, (sub_ptr, sub_len));
                            continue;
                        }
                    }
                    if let Op::Len { dest, source } = other {
                        if fused_get_len_bins.contains(&source.0) {
                            regs[dest.0] = vec![regs[source.0][0]];
                            continue;
                        }
                        if let Some(&actual_len) = fused_get_actual_len.get(&source.0) {
                            regs[dest.0] = vec![actual_len];
                            continue;
                        }
                        if let Some(&group_idx) = fused_walk.len_map.get(&source.0) {
                            regs[dest.0] = vec![builder.use_var(walk_len_vars[group_idx])];
                            continue;
                        }
                        if let Some(&(_, sub_len)) = ephemeral_bin_slices.get(source) {
                            regs[dest.0] = vec![sub_len];
                            continue;
                        }
                        if func.kinds[source.0] == ValueShape::Binary {
                            let (p, l) = if let Some(&pair) = entry_bin_hdrs.get(source) {
                                pair
                            } else if let Some(&pair) = block_bin_hdrs.get(source) {
                                pair
                            } else {
                                let hdr = super::ops::sequence_header(&mut builder, ctx_ptr, regs[source.0][0], super::OFF_BINARY_HEADERS_PTR);
                                let pty = builder.func.dfg.value_type(ctx_ptr);
                                let p = builder.ins().load(pty, MemFlags::trusted(), hdr, 0);
                                let l = builder.ins().load(types::I64, MemFlags::trusted(), hdr, 8);
                                block_bin_hdrs.insert(*source, (p, l));
                                (p, l)
                            };
                            regs[dest.0] = vec![l];
                            if view_lengths.contains(dest) {
                                view_data.insert(*dest, p);
                            }
                            continue;
                        }
                    }
                    let moved = vector_plan
                        .as_ref()
                        .is_some_and(|p| p.moves_update_source(b_idx, op_idx))
                        || binary_slice_plan.moved.contains(&(b_idx, op_idx));
                    if let Op::TextConcat { dest, .. } = other {
                        if ephemeral_concat_map_keys.contains_key(dest) {
                            continue;
                        }
                    }
                    if let Op::TextConcat { dest, left, right } = other {
                        if let Some(Op::Const { dest: literal, value: celc_mir::sum_layout::Value::Text(s) }) =
                            op_idx.checked_sub(1).map(|i| &mir_block.operations[i]) {
                            if moved && right == literal && func.kinds[dest.0] == ValueShape::HeapText && s.len() <= 8 {
                                let mut bytes = [0; 8];
                                bytes[..s.len()].copy_from_slice(s.as_bytes());
                                let word = builder.ins().iconst(types::I64, i64::from_le_bytes(bytes));
                                let left_val = regs[left.0][0];

                                let fast_handle = builder.ins().load(types::I64, MemFlags::trusted(), ctx_ptr, super::OFF_TEXT_FAST_HANDLE);
                                let is_fast_handle = builder.ins().icmp(IntCC::Equal, left_val, fast_handle);
                                let fast_len = builder.ins().load(types::I64, MemFlags::trusted(), ctx_ptr, super::OFF_TEXT_FAST_LEN);
                                let fast_cap = builder.ins().load(types::I64, MemFlags::trusted(), ctx_ptr, super::OFF_TEXT_FAST_CAP);
                                let end_word = builder.ins().iadd_imm(fast_len, 8);
                                let has_room = builder.ins().icmp(IntCC::UnsignedLessThanOrEqual, end_word, fast_cap);
                                let can_fast = builder.ins().band(is_fast_handle, has_room);

                                let fast_blk = builder.create_block();
                                let slow_blk = builder.create_block();
                                let join_blk = builder.create_block();
                                builder.append_block_param(join_blk, types::I64);
                                builder.set_cold_block(slow_blk);

                                builder.ins().brif(can_fast, fast_blk, &[], slow_blk, &[]);

                                builder.switch_to_block(fast_blk);
                                builder.seal_block(fast_blk);
                                let pty = builder.func.dfg.value_type(ctx_ptr);
                                let base_ptr = builder.ins().load(pty, MemFlags::trusted(), ctx_ptr, super::OFF_TEXT_FAST_PTR);
                                let write_ptr = builder.ins().iadd(base_ptr, fast_len);
                                builder.ins().store(MemFlags::new().with_notrap(), word, write_ptr, 0);
                                let new_len = builder.ins().iadd_imm(fast_len, s.len() as i64);
                                builder.ins().store(MemFlags::trusted(), new_len, ctx_ptr, super::OFF_TEXT_FAST_LEN);
                                builder.ins().jump(join_blk, &[left_val]);

                                builder.switch_to_block(slow_blk);
                                builder.seal_block(slow_blk);
                                let len = builder.ins().iconst(types::I8, s.len() as i64);
                                let call = helpers.call_text_append_word(&mut builder, &[ctx_ptr, left_val, word, len]);
                                let slow_res = builder.inst_results(call)[0];
                                super::ops::check_ctx_fault(&mut builder, ctx_ptr, op_fault_block);
                                builder.ins().jump(join_blk, &[slow_res]);

                                builder.switch_to_block(join_blk);
                                builder.seal_block(join_blk);
                                regs[dest.0] = vec![builder.block_params(join_blk)[0]];
                                continue;
                            }
                        }
                    }
                    let index_read = match other {
                        Op::Index { dest, source, .. } => {
                            let sv_view = local_scratch_vec
                                .iter()
                                .chain(extra_cached_vecs.iter())
                                .find(|sv| sv.8.contains(source))
                                .map(|sv| (builder.use_var(sv.5), builder.use_var(sv.6)));
                            let hoisted_view = ephemeral_bin_slices.get(source).copied()
                                .or_else(|| entry_bin_hdrs.get(source).copied())
                                .or_else(|| entry_vec_hdrs.get(source).copied())
                                .or(sv_view)
                                .or_else(|| views.get(dest).and_then(|len| view_data.get(len).map(|&data| (data, regs[len.0][0]))))
                                .or_else(|| {
                                    if func.kinds[source.0] == ValueShape::Binary {
                                        if let Some(&pair) = block_bin_hdrs.get(source) {
                                            Some(pair)
                                        } else {
                                            let hdr = super::ops::sequence_header(&mut builder, ctx_ptr, regs[source.0][0], super::OFF_BINARY_HEADERS_PTR);
                                            let pty = builder.func.dfg.value_type(ctx_ptr);
                                            let p = builder.ins().load(pty, MemFlags::trusted(), hdr, 0);
                                            let l = builder.ins().load(types::I64, MemFlags::trusted(), hdr, 8);
                                            block_bin_hdrs.insert(*source, (p, l));
                                            Some((p, l))
                                        }
                                    } else {
                                        None
                                    }
                                });
                            let is_lens = lens_in_place_ops.contains(&(b_idx, op_idx));
                            super::ops::IndexRead {
                                view: if is_lens { None } else { hoisted_view },
                                guarded: guarded_indices.contains_key(dest)
                                    || guarded_safe_ops.is_some_and(|gs| gs.contains(dest)),
                                same_elem_base: None,
                                elide_clone: elided_clones.contains(dest),
                                lens_in_place: is_lens,
                                concat_key_pair: None,
                            }
                        }
                        Op::WithIndex { dest, source, index, .. } => super::ops::IndexRead {
                            view: None,
                            guarded: guarded_indices.contains_key(dest)
                                || guarded_safe_ops.is_some_and(|gs| gs.contains(dest)),
                            same_elem_base: loaded_elem.get(&(*source, *index)).copied(),
                            elide_clone: false,
                            lens_in_place: false,
                            concat_key_pair: None,
                        },
                        Op::MapGet { dest, key, .. } => super::ops::IndexRead {
                            elide_clone: elided_clones.contains(dest),
                            concat_key_pair: ephemeral_concat_map_keys
                                .get(key)
                                .map(|&(lr, rr)| (regs[lr.0][0], regs[rr.0][0])),
                            ..Default::default()
                        },
                        _ => Default::default(),
                    };
                    if let Some(st) = jit_stats.as_mut() {
                        match other {
                            Op::Index { source, .. } => {
                                if matches!(func.kinds[source.0], ValueShape::Map(_)) {
                                    st.map_ops_c += 1;
                                } else {
                                    st.idx_total += 1;
                                    if index_read.guarded { st.idx_guarded += 1; }
                                    if index_read.view.is_some() { st.idx_hoisted += 1; }
                                }
                            }
                            Op::WithIndex { value, .. } => {
                                st.with_idx_total += 1;
                                if moved {
                                    st.with_idx_inlined += 1;
                                    if index_read.guarded { st.with_idx_guarded += 1; }
                                    if let Some(br) = index_read.same_elem_base {
                                        let src_vals = &regs[value.0];
                                        st.sparse_total += src_vals.len() as u32;
                                        for (i, val) in src_vals.iter().enumerate() {
                                            if regs[br.0].get(i) == Some(val) {
                                                st.sparse_skipped += 1;
                                            }
                                        }
                                    }
                                } else {
                                    st.with_idx_fallback += 1;
                                }
                            }
                            Op::VecPush { .. } => {
                                st.push_total += 1;
                                if moved { st.push_inlined += 1; } else { st.push_fallback += 1; }
                            }
                            Op::VecPop { .. } => {
                                st.pop_total += 1;
                                if moved { st.pop_inlined += 1; } else { st.pop_fallback += 1; }
                            }
                            Op::VecInsert { .. } => st.vec_insert_c += 1,
                            Op::VecRemove { .. } => st.vec_remove_c += 1,
                            Op::MapGet { .. } | Op::MapPut { .. } | Op::MapRemove { .. } => st.map_ops_c += 1,
                            _ => {}
                        }
                    }
                    if let Op::Slice { dest, .. } = other {
                        if elided_bin_slices.contains(&dest.0) {
                            let zero = builder.ins().iconst(types::I64, 0);
                            regs[dest.0] = vec![zero];
                            continue;
                        }
                    }
                    if let Op::Len { dest, .. } = other {
                        if let Some(&(src_reg, start_reg, end_reg)) = elided_bin_slice_lens.get(&dest.0) {
                            let h = regs[src_reg.0][0];
                            let hdrs = builder.ins().load(types::I64, MemFlags::trusted(), ctx_ptr, OFF_BINARY_HEADERS_PTR);
                            let off = builder.ins().ishl_imm(h, 4);
                            let addr = builder.ins().iadd(hdrs, off);
                            let blen = builder.ins().load(types::I64, MemFlags::trusted(), addr, 8);
                            let st = regs[start_reg.0][0];
                            let en = regs[end_reg.0][0];
                            let bad1 = builder.ins().icmp(IntCC::UnsignedGreaterThan, st, en);
                            let bad2 = builder.ins().icmp(IntCC::UnsignedGreaterThan, en, blen);
                            let bad = builder.ins().bor(bad1, bad2);
                            super::ops::trap_if(&mut builder, bad, op_fault_block, super::FAULT_BOUNDS);
                            let diff = builder.ins().isub(en, st);
                            regs[dest.0] = vec![diff];
                            continue;
                        }
                    }
                    if let Op::Const { dest, .. } = other {
                        if fused_const_bin_skips.contains(&dest.0) {
                            let zero = builder.ins().iconst(types::I64, 0);
                            regs[dest.0] = vec![zero];
                            continue;
                        }
                    }
                    if let Op::BinaryConcat { dest, .. } = other {
                        if ephemeral_blobs.contains_key(&dest.0) {
                            let zero = builder.ins().iconst(types::I64, 0);
                            regs[dest.0] = vec![zero];
                            continue;
                        }
                        if let Some(fused_kind) = fused_const_bin_concats.get(&dest.0) {
                            let call = match *fused_kind {
                                FusedConstBinConcat::PackU64Const { word, little, const_id } => {
                                    let w = regs[word.0][0];
                                    let l_raw = regs[little.0][0];
                                    let l = if builder.func.dfg.value_type(l_raw) == types::I8 {
                                        l_raw
                                    } else {
                                        builder.ins().ireduce(types::I8, l_raw)
                                    };
                                    let cid = builder.ins().iconst(types::I64, const_id as i64);
                                    helpers.call_binary_pack_u64_concat_const(&mut builder, &[ctx_ptr, w, l, cid])
                                }
                                FusedConstBinConcat::LeftConst { left, const_id } => {
                                    let cid = builder.ins().iconst(types::I64, const_id as i64);
                                    let m_flag = builder.ins().iconst(types::I8, i64::from(moved));
                                    helpers.call_binary_concat_const(&mut builder, &[ctx_ptr, regs[left.0][0], cid, m_flag])
                                }
                            };
                            let h = builder.inst_results(call)[0];
                            super::ops::check_ctx_fault(&mut builder, ctx_ptr, op_fault_block);
                            regs[dest.0] = vec![h];
                            block_bin_hdrs.clear();
                            continue;
                        }
                    }
                    lower_op(
                        &mut builder,
                        func,
                        other,
                        &mut regs,
                        &const_ints,
                        ctx_ptr,
                        op_fault_block,
                        &mut helpers,
                        moved,
                        const_texts,
                        const_bytes,
                        clone_shapes,
                        index_read,
                    )?;
                    if matches!(
                        other,
                        Op::Slice { .. }
                            | Op::BinaryNew { .. }
                            | Op::BinaryPush { .. }
                            | Op::BinaryConcat { .. }
                            | Op::Clone { .. }
                    ) {
                        block_bin_hdrs.clear();
                    }
                    match other {
                        Op::Index { dest, source, index }
                            if matches!(func.kinds[source.0], ValueShape::Vector(_) | ValueShape::Array(_, _)) =>
                        {
                            let did_not_clone = !super::needs_deep_clone(&func.kinds[dest.0])
                                || elided_clones.contains(dest)
                                || lens_in_place_ops.contains(&(b_idx, op_idx));
                            if did_not_clone {
                                loaded_elem.insert((*source, *index), *dest);
                            }
                        }
                        _ => {
                            if let Some(mutated) = celc_mir::vector_liveness::updated_source(other) {
                                loaded_elem.retain(|(v, _), _| *v != mutated);
                            }
                        }
                    }
                    if let Op::Len { dest, source } = other {
                        if view_lengths.contains(dest) {
                            if let ValueShape::Slice(elem) = &func.kinds[source.0] {
                                let (data, _) = super::ops::load_slice_view_guarded(
                                    &mut builder,
                                    ctx_ptr,
                                    elem,
                                    regs[source.0][0],
                                    regs[source.0][1],
                                )?;
                                view_data.insert(*dest, data);
                            } else {
                                let offset = if func.kinds[source.0] == ValueShape::Binary {
                                    super::OFF_BINARY_HEADERS_PTR
                                } else { super::OFF_VEC_HEADERS_PTR };
                                let hdr = super::ops::sequence_header(&mut builder, ctx_ptr, regs[source.0][0], offset);
                                let pointer_type = builder.func.dfg.value_type(ctx_ptr);
                                let data = builder.ins().load(pointer_type, MemFlags::trusted(), hdr, 0);
                                view_data.insert(*dest, data);
                            }
                        }
                    }
                }
            }
        }

        flush_pending_binary(&mut builder, &mut helpers, &mut pending_bin, &mut regs, block_op_fault_block);
        if b_idx == 0 && no_binary_alloc_after_block0 {
            let pty = builder.func.dfg.value_type(ctx_ptr);
            for op in &mir_block.operations {
                for r in celc_mir::nested::defined_register_iter(op) {
                    if func.kinds[r.0] == ValueShape::Binary
                        && cross_block_uses.contains(&r)
                        && !regs[r.0].is_empty()
                        && !entry_bin_hdrs.contains_key(&r)
                        && !ephemeral_packed_bins.contains_key(&r)
                    {
                        let hdr = super::ops::sequence_header(&mut builder, ctx_ptr, regs[r.0][0], super::OFF_BINARY_HEADERS_PTR);
                        let p = builder.ins().load(pty, MemFlags::trusted(), hdr, 0);
                        let l = builder.ins().load(types::I64, MemFlags::trusted(), hdr, 8);
                        entry_bin_hdrs.insert(r, (p, l));
                    }
                }
            }
        }
        let emit_phi_args = |builder: &mut FunctionBuilder,
                             helpers: &mut RuntimeHelperRefs<'_>,
                             target: usize,
                             regs: &[Vec<ClifVal>],
                             clone_shapes: &mut Vec<ValueShape>|
         -> Result<Vec<ClifVal>, String> {
            let mut out = Vec::new();
            let copy_dests = copies.get(&(b_idx, target));
            for (dest, sources) in &block_phis[target] {
                let src = sources
                    .iter()
                    .find(|(pred, _)| pred.0 == b_idx)
                    .map(|(_, r)| *r)
                    .ok_or_else(|| format!("missing phi source for pred {b_idx} -> {target}"))?;
                if copy_dests.is_some_and(|dests| dests.contains(dest)) {
                    let cloned = lower_clone_value(
                        builder,
                        &func.kinds[dest.0],
                        &regs[src.0],
                        ctx_ptr,
                        fault_block,
                        helpers,
                        clone_shapes,
                    )?;
                    out.extend_from_slice(&cloned);
                } else {
                    out.extend_from_slice(&regs[src.0]);
                }
            }
            Ok(out)
        };

        'emit_exit: {
        match &mir_block.exit {
            Some(Exit::Jump(target)) => {
                if !has_fault_targets && !copies.contains_key(&(b_idx, target.0)) {
                    if let Some(rcl) = reverse_cons_loop.as_ref().filter(|r| r.pre_block == b_idx && r.hdr_block == target.0) {
                        let (_, _, _, _, _, sv_ptr_var, sv_len_var, _, _) = local_scratch_vec.as_ref().unwrap();
                        let orig_args = emit_phi_args(&mut builder, &mut helpers, target.0, &regs, clone_shapes)?;
                        let mut i_off = None;
                        let mut list_off = None;
                        let mut off = 0usize;
                        for (dest, _) in &block_phis[target.0] {
                            let w = ShapeLayout::of(&func.kinds[dest.0]).unwrap().slots.len();
                            if *dest == rcl.i_phi {
                                i_off = Some(off);
                            } else if *dest == rcl.list_phi {
                                list_off = Some(off);
                            }
                            off += w;
                        }
                        if let (Some(i_off), Some(list_off)) = (i_off, list_off) {
                            let i_init = orig_args[i_off];
                            let list_len = rcl.list_slots.len();
                            let sv_len = builder.use_var(*sv_len_var);
                            let i_pos = builder.ins().icmp_imm(IntCC::UnsignedGreaterThan, i_init, 0);
                            let in_vec = builder.ins().icmp(IntCC::UnsignedLessThanOrEqual, i_init, sv_len);
                            let cur_len = builder.ins().load(types::I64, MemFlags::trusted(), ctx_ptr, OFF_HEAP_CELLS_LEN);
                            let pure_cap = builder.ins().load(types::I64, MemFlags::trusted(), ctx_ptr, OFF_HEAP_PURE_CAP);
                            let cap_ok = builder.ins().icmp(IntCC::UnsignedLessThanOrEqual, cur_len, pure_cap);
                            let avail = builder.ins().isub(pure_cap, cur_len);
                            let room_ok = builder.ins().icmp(IntCC::UnsignedLessThanOrEqual, i_init, avail);
                            let cur_fuel = fuel.get(&mut builder);
                            let i_plus_1 = builder.ins().iadd_imm(i_init, 1);
                            let needed_fuel = if rcl.hdr_cost <= 1 {
                                i_plus_1
                            } else {
                                builder.ins().imul_imm(i_plus_1, rcl.hdr_cost as i64)
                            };
                            let fuel_ok = builder.ins().icmp(IntCC::SignedGreaterThanOrEqual, cur_fuel, needed_fuel);
                            let g1 = builder.ins().band(i_pos, in_vec);
                            let g2 = builder.ins().band(cap_ok, room_ok);
                            let g3 = builder.ins().band(g2, fuel_ok);
                            let all_ok = builder.ins().band(g1, g3);

                            let bulk_entry = builder.create_block();
                            let bulk_loop = builder.create_block();
                            let bulk_done = builder.create_block();
                            let ptr_ty = builder.func.dfg.value_type(ctx_ptr);
                            builder.append_block_param(bulk_loop, types::I64); // rem
                            builder.append_block_param(bulk_loop, ptr_ty);     // src_ptr
                            builder.append_block_param(bulk_loop, ptr_ty);     // cell_ptr
                            builder.append_block_param(bulk_loop, types::I64); // next_h
                            for &ty in &rcl.list_slots {
                                builder.append_block_param(bulk_loop, ty);
                            }
                            builder.append_block_param(bulk_done, types::I64); // final_len
                            for &ty in &rcl.list_slots {
                                builder.append_block_param(bulk_done, ty);
                            }

                            builder.ins().brif(all_ok, bulk_entry, &[], mir_blocks[target.0], &orig_args);

                            builder.switch_to_block(bulk_entry);
                            let spent = if rcl.hdr_cost == 0 {
                                builder.ins().iconst(types::I64, 0)
                            } else if rcl.hdr_cost == 1 {
                                i_init
                            } else {
                                builder.ins().imul_imm(i_init, rcl.hdr_cost as i64)
                            };
                            let new_fuel = builder.ins().isub(cur_fuel, spent);
                            fuel.set(&mut builder, new_fuel);
                            let inline_ptr = builder.ins().load(ptr_ty, MemFlags::trusted(), ctx_ptr, OFF_HEAP_INLINE_PTR);
                            let cell_off0 = builder.ins().ishl_imm(cur_len, 5);
                            let cell_ptr0 = builder.ins().iadd(inline_ptr, cell_off0);
                            let sv_ptr = builder.use_var(*sv_ptr_var);
                            let src_off0 = if rcl.elem_slots == 1 {
                                builder.ins().ishl_imm(i_init, 3)
                            } else {
                                builder.ins().ishl_imm(i_init, 4)
                            };
                            let src_ptr0 = builder.ins().iadd(sv_ptr, src_off0);
                            let mut init_loop_args = Vec::with_capacity(4 + list_len);
                            init_loop_args.push(i_init);
                            init_loop_args.push(src_ptr0);
                            init_loop_args.push(cell_ptr0);
                            init_loop_args.push(cur_len);
                            init_loop_args.extend_from_slice(&orig_args[list_off..list_off + list_len]);
                            builder.ins().jump(bulk_loop, &init_loop_args);

                            builder.switch_to_block(bulk_loop);
                            let lp = builder.block_params(bulk_loop).to_vec();
                            let rem = lp[0];
                            let src_ptr = lp[1];
                            let cell_ptr = lp[2];
                            let next_h = lp[3];
                            let stride = (rcl.elem_slots as i64) * 8;
                            let src_next = builder.ins().iadd_imm(src_ptr, -stride);
                            let l0_ext = builder.ins().uextend(types::I64, lp[4]);
                            builder.ins().store(MemFlags::trusted(), l0_ext, cell_ptr, 0);
                            for k in 1..list_len {
                                builder.ins().store(MemFlags::trusted(), lp[4 + k], cell_ptr, (k as i32) * 8);
                            }
                            let one_i8 = builder.ins().iconst(types::I8, 1);
                            let e0 = builder.ins().load(types::I64, MemFlags::trusted(), src_next, 0);
                            let cell_next = builder.ins().iadd_imm(cell_ptr, 32);
                            let h_next = builder.ins().iadd_imm(next_h, 1);
                            let rem_next = builder.ins().iadd_imm(rem, -1);
                            let cont = builder.ins().icmp_imm(IntCC::NotEqual, rem_next, 0);
                            let mut next_loop_args = Vec::with_capacity(4 + list_len);
                            next_loop_args.push(rem_next);
                            next_loop_args.push(src_next);
                            next_loop_args.push(cell_next);
                            next_loop_args.push(h_next);
                            next_loop_args.push(one_i8);
                            next_loop_args.push(e0);
                            let mut done_jump_args = Vec::with_capacity(1 + list_len);
                            done_jump_args.push(h_next);
                            done_jump_args.push(one_i8);
                            done_jump_args.push(e0);
                            if rcl.elem_slots == 2 {
                                let e1 = builder.ins().load(types::I64, MemFlags::trusted(), src_next, 8);
                                next_loop_args.push(e1);
                                done_jump_args.push(e1);
                            }
                            next_loop_args.push(next_h);
                            done_jump_args.push(next_h);
                            builder.ins().brif(cont, bulk_loop, &next_loop_args, bulk_done, &done_jump_args);

                            builder.switch_to_block(bulk_done);
                            let dp = builder.block_params(bulk_done).to_vec();
                            let final_len = dp[0];
                            builder.ins().store(MemFlags::trusted(), final_len, ctx_ptr, OFF_HEAP_CELLS_LEN);
                            builder.ins().store(MemFlags::trusted(), final_len, ctx_ptr, OFF_HEAP_PURE_PREFIX);
                            let mut final_args = orig_args;
                            final_args[i_off] = builder.ins().iconst(types::I64, 0);
                            final_args[list_off..(list_len + list_off)].copy_from_slice(&dp[1..(list_len + 1)]);
                            builder.ins().jump(mir_blocks[target.0], &final_args);
                            break 'emit_exit;
                        }
                    }
                    if let Some(threaded) = resolve_const_jump(func, &costs, &block_phis, &cross_block_uses, b_idx, target.0, &const_ints, None) {
                        threaded_targets[threaded] = true;
                            builder.ins().jump(mir_blocks[threaded], &[]);
                        break 'emit_exit;
                    }
                }
                let mut args = emit_phi_args(&mut builder, &mut helpers, target.0, &regs, clone_shapes)?;
                if let Some(marks) = loop_arena_preheaders.get(&b_idx) {
                    for &ss in marks {
                        let mark_addr = builder.ins().stack_addr(mod_ptr_ty, ss, 0);
                        helpers.call_loop_arena_mark8(&mut builder, &[ctx_ptr, mark_addr]);
                    }
                }
                if rpo_pos[b_idx] >= rpo_pos[target.0] {
                    if let Some(&(_, ss)) = loop_arena_headers.get(&target.0) {
                        let mark_addr = builder.ins().stack_addr(mod_ptr_ty, ss, 0);
                        helpers.call_loop_arena_rewind8(&mut builder, &[ctx_ptr, mark_addr]);
                    }
                }
                if let Some(info) = split_loops.get(&target.0) {
                    if rpo_pos[b_idx] >= rpo_pos[target.0] {
                        for &inv in &info.invariants {
                            args.extend_from_slice(&regs[inv.0]);
                        }
                        if let Some(uc) = info.unroll_check {
                            builder.ins().jump(uc, &args);
                        } else {
                            let new_slice = helpers.safepoint.counter.subtract(&mut builder, costs[target.0]);
                            let need_sp = builder.ins().icmp_imm(IntCC::SignedLessThan, new_slice, 0);
                            builder.ins().brif(need_sp, info.outer_header, &args, info.inner_header, &args);
                        }
                    } else {
                        builder.ins().jump(mir_blocks[target.0], &args);
                    }
                } else {
                    builder.ins().jump(mir_blocks[target.0], &args);
                }
            }
            Some(Exit::Branch { .. }) if dispatch_plan.is_some() => {
                let plan = dispatch_plan.unwrap();
                super::shared_fast_ops::lower_int_dispatch_br_table(
                    &mut builder,
                    plan,
                    regs[plan.scrutinee.0][0],
                    b_idx,
                    &mir_blocks,
                    &dispatch_param_slots,
                    dispatch_tables,
                    &mut helpers,
                    mod_ptr_ty,
                );
                break 'emit_exit;
            }
            Some(Exit::Branch { condition, yes, no }) => {
                if let Some(c) = const_ints[condition.0] {
                    let chosen = if c != 0 { *yes } else { *no };
                    if !has_fault_targets && !copies.contains_key(&(b_idx, chosen.0)) {
                        if let Some(threaded) = resolve_const_jump(func, &costs, &block_phis, &cross_block_uses, b_idx, chosen.0, &const_ints, None) {
                            threaded_targets[threaded] = true;
                            builder.ins().jump(mir_blocks[threaded], &[]);
                            break 'emit_exit;
                        }
                    }
                    let args = emit_phi_args(&mut builder, &mut helpers, chosen.0, &regs, clone_shapes)?;
                    builder.ins().jump(mir_blocks[chosen.0], &args);
                    break 'emit_exit;
                }
                let cond = regs[condition.0][0];
                let join_needs_copy = match (&func.blocks[yes.0].exit, &func.blocks[no.0].exit) {
                    (Some(Exit::Jump(j1)), Some(Exit::Jump(j2))) if j1 == j2 => {
                        copies.contains_key(&(yes.0, j1.0)) || copies.contains_key(&(no.0, j2.0))
                    }
                    _ => false,
                };
                if !has_fault_targets && !join_needs_copy && !threaded_targets[yes.0] && !threaded_targets[no.0] {
                    // Branchless fusion for 2-arm constant-word TextConcat diamonds:
                    //   if cond { text = str_concat(text, lit1) } else { text = str_concat(text, lit2) }
                    // when |lit1| == |lit2| <= 8 and both concats move the same HeapText source.
                    if let (Some(Exit::Jump(j1)), Some(Exit::Jump(j2))) =
                        (&func.blocks[yes.0].exit, &func.blocks[no.0].exit)
                    {
                        if j1 == j2
                            && !split_loops.contains_key(&j1.0)
                            && predecessors[yes.0] == 1
                            && predecessors[no.0] == 1
                            && !needs_safepoint[yes.0]
                            && !needs_safepoint[no.0]
                            && block_phis[j1.0].len() == 1
                            && func.blocks[yes.0].operations.len() == 2
                            && func.blocks[no.0].operations.len() == 2
                        {
                            if let (
                                [Op::Const { dest: l1, value: celc_mir::sum_layout::Value::Text(s1) }, Op::TextConcat { dest: d1, left: src1, right: r1 }],
                                [Op::Const { dest: l2, value: celc_mir::sum_layout::Value::Text(s2) }, Op::TextConcat { dest: d2, left: src2, right: r2 }],
                            ) = (
                                func.blocks[yes.0].operations.as_slice(),
                                func.blocks[no.0].operations.as_slice(),
                            ) {
                                let (phi_dest, phi_srcs) = &block_phis[j1.0][0];
                                let moved1 = vector_plan.as_ref().is_some_and(|p| p.moves_update_source(yes.0, 1));
                                let moved2 = vector_plan.as_ref().is_some_and(|p| p.moves_update_source(no.0, 1));
                                if moved1
                                    && moved2
                                    && src1 == src2
                                    && r1 == l1
                                    && r2 == l2
                                    && s1.len() == s2.len()
                                    && s1.len() <= 8
                                    && func.kinds[src1.0] == ValueShape::HeapText
                                    && func.kinds[d1.0] == ValueShape::HeapText
                                    && func.kinds[d2.0] == ValueShape::HeapText
                                    && func.kinds[phi_dest.0] == ValueShape::HeapText
                                    && phi_srcs.len() == 2
                                    && phi_srcs.iter().any(|&(b, r)| b == *yes && r == *d1)
                                    && phi_srcs.iter().any(|&(b, r)| b == *no && r == *d2)
                                {
                                    selected[yes.0] = true;
                                    selected[no.0] = true;
                                    let mut b1 = [0u8; 8];
                                    let mut b2 = [0u8; 8];
                                    b1[..s1.len()].copy_from_slice(s1.as_bytes());
                                    b2[..s2.len()].copy_from_slice(s2.as_bytes());
                                    let w1 = builder.ins().iconst(types::I64, i64::from_le_bytes(b1));
                                    let w2 = builder.ins().iconst(types::I64, i64::from_le_bytes(b2));
                                    let word = builder.ins().select(cond, w1, w2);
                                    let left_val = regs[src1.0][0];

                                    let fast_handle = builder.ins().load(types::I64, MemFlags::trusted(), ctx_ptr, super::OFF_TEXT_FAST_HANDLE);
                                    let is_fast_handle = builder.ins().icmp(IntCC::Equal, left_val, fast_handle);
                                    let fast_len = builder.ins().load(types::I64, MemFlags::trusted(), ctx_ptr, super::OFF_TEXT_FAST_LEN);
                                    let fast_cap = builder.ins().load(types::I64, MemFlags::trusted(), ctx_ptr, super::OFF_TEXT_FAST_CAP);
                                    let end_word = builder.ins().iadd_imm(fast_len, 8);
                                    let has_room = builder.ins().icmp(IntCC::UnsignedLessThanOrEqual, end_word, fast_cap);
                                    let can_fast = builder.ins().band(is_fast_handle, has_room);

                                    let fast_blk = builder.create_block();
                                    let slow_blk = builder.create_block();
                                    let join_blk = builder.create_block();
                                    builder.append_block_param(join_blk, types::I64);
                                    builder.set_cold_block(slow_blk);

                                    builder.ins().brif(can_fast, fast_blk, &[], slow_blk, &[]);

                                    builder.switch_to_block(fast_blk);
                                    builder.seal_block(fast_blk);
                                    let pty = builder.func.dfg.value_type(ctx_ptr);
                                    let base_ptr = builder.ins().load(pty, MemFlags::trusted(), ctx_ptr, super::OFF_TEXT_FAST_PTR);
                                    let write_ptr = builder.ins().iadd(base_ptr, fast_len);
                                    builder.ins().store(MemFlags::new().with_notrap(), word, write_ptr, 0);
                                    let new_len = builder.ins().iadd_imm(fast_len, s1.len() as i64);
                                    builder.ins().store(MemFlags::trusted(), new_len, ctx_ptr, super::OFF_TEXT_FAST_LEN);
                                    builder.ins().jump(join_blk, &[left_val]);

                                    builder.switch_to_block(slow_blk);
                                    builder.seal_block(slow_blk);
                                    let len_val = builder.ins().iconst(types::I8, s1.len() as i64);
                                    let call = helpers.call_text_append_word(&mut builder, &[ctx_ptr, left_val, word, len_val]);
                                    let slow_res = builder.inst_results(call)[0];
                                    super::ops::check_ctx_fault(&mut builder, ctx_ptr, fault_block);
                                    builder.ins().jump(join_blk, &[slow_res]);

                                    builder.switch_to_block(join_blk);
                                    builder.seal_block(join_blk);
                                    let res = builder.block_params(join_blk)[0];
                                    builder.ins().jump(mir_blocks[j1.0], &[res]);
                                    break 'emit_exit;
                                }
                            }
                        }
                    }
                    if let Some((join, mut args)) = super::branches::select_increment(func, *yes, *no, &predecessors,
                        &needs_safepoint, &block_phis, &safe_midpoint_ops, &mut builder, cond, &mut regs, fault_block) {
                        selected[yes.0] = true;
                        selected[no.0] = true;
                        if let Some(info) = split_loops.get(&join.0) {
                            if rpo_pos[b_idx] >= rpo_pos[join.0] {
                                for &inv in &info.invariants {
                                    args.extend_from_slice(&regs[inv.0]);
                                }
                                let new_slice = helpers.safepoint.counter.subtract(&mut builder, costs[join.0]);
                                let need_sp = builder.ins().icmp_imm(IntCC::SignedLessThan, new_slice, 0);
                                builder.ins().brif(need_sp, info.outer_header, &args, info.inner_header, &args);
                                break 'emit_exit;
                            }
                        }
                        builder.ins().jump(mir_blocks[join.0], &args);
                        break 'emit_exit;
                    }
                    let is_split_loop = |b: usize| split_loops.contains_key(&b);
                    // Merge 2..=8-arm switch/diamond where every arm calls the exact same pure inlineable
                    // leaf function with 1-slot scalar or packed-binary arguments (`case sel of c0 -> f(a0); ...`),
                    // selecting the argument via `cmov` (`select`) and inlining `f` once instead of duplicating `f`.
                    enum CallSelectTree {
                        Arm { blk: usize, arg_regs: Vec<Reg>, dest_reg: Reg },
                        Split { blk: usize, cond_reg: Reg, yes: Box<CallSelectTree>, no: Box<CallSelectTree> },
                    }
                    if let Some((join, y_tree, n_tree, carrier_regs, param_packed_lens, leaf, l_cost, interior_blks, arm_cost_val)) =
                        (|| -> Option<(MirBlock, CallSelectTree, CallSelectTree, Vec<Reg>, Vec<Option<usize>>, &Function, usize, Vec<usize>, u64)> {
                        #[allow(clippy::too_many_arguments)]
                        fn parse_call_tree(
                            func: &Function,
                            parent: usize,
                            cur: usize,
                            depth: usize,
                            predecessors: &[usize],
                            needs_safepoint: &[bool],
                            costs: &[u64],
                            block_phis: &[Vec<(Reg, Vec<(MirBlock, Reg)>)>],
                            copies: &HashMap<(usize, usize), std::collections::HashSet<Reg>>,
                            threaded_targets: &[bool],
                            is_split_loop: &dyn Fn(usize) -> bool,
                            interior: &mut Vec<usize>,
                            join_out: &mut Option<MirBlock>,
                            callee_out: &mut Option<(String, usize, u64)>,
                        ) -> Option<CallSelectTree> {
                            if depth > 6
                                || predecessors[cur] != 1
                                || needs_safepoint[cur]
                                || !block_phis[cur].is_empty()
                                || copies.contains_key(&(parent, cur))
                                || threaded_targets[cur]
                                || is_split_loop(cur)
                                || interior.contains(&cur)
                                || func.blocks[cur].fault_target != func.blocks[parent].fault_target
                            {
                                return None;
                            }
                            let blk = &func.blocks[cur];
                            match *blk.exit.as_ref()? {
                                Exit::Jump(j) => {
                                    if copies.contains_key(&(cur, j.0)) {
                                        return None;
                                    }
                                    if blk.operations.is_empty() && costs[cur] == 0 {
                                        interior.push(cur);
                                        return parse_call_tree(
                                            func, cur, j.0, depth + 1, predecessors, needs_safepoint, costs,
                                            block_phis, copies, threaded_targets, is_split_loop, interior, join_out, callee_out,
                                        );
                                    }
                                    let [Op::Call { dest, name, args }] = blk.operations.as_slice() else {
                                        return None;
                                    };
                                    if args.is_empty() || args.len() > 4 {
                                        return None;
                                    }
                                    match *join_out {
                                        None => *join_out = Some(j),
                                        Some(prev_j) if prev_j == j => {}
                                        _ => return None,
                                    }
                                    match callee_out {
                                        None => *callee_out = Some((name.clone(), args.len(), costs[cur])),
                                        Some((prev_n, prev_arity, prev_cost)) => {
                                            if prev_n != name || *prev_arity != args.len() || *prev_cost != costs[cur] {
                                                return None;
                                            }
                                        }
                                    }
                                    interior.push(cur);
                                    Some(CallSelectTree::Arm { blk: cur, arg_regs: args.clone(), dest_reg: *dest })
                                }
                                Exit::Branch { condition, yes, no } => {
                                    if costs[cur] != 0 || blk.operations.len() > 4 {
                                        return None;
                                    }
                                    for op in &blk.operations {
                                        match op {
                                            Op::Const { dest, value } => {
                                                if !matches!(
                                                    (&func.kinds[dest.0], value),
                                                    (ValueShape::U64, celc_mir::sum_layout::Value::U64(_))
                                                        | (ValueShape::I64, celc_mir::sum_layout::Value::I64(_))
                                                        | (ValueShape::Bool, celc_mir::sum_layout::Value::Bool(_))
                                                ) {
                                                    return None;
                                                }
                                            }
                                            Op::Equal { left, .. } => {
                                                if !matches!(func.kinds[left.0], ValueShape::U64 | ValueShape::I64 | ValueShape::Bool) {
                                                    return None;
                                                }
                                            }
                                            _ => return None,
                                        }
                                    }
                                    interior.push(cur);
                                    let y = parse_call_tree(
                                        func, cur, yes.0, depth + 1, predecessors, needs_safepoint, costs,
                                        block_phis, copies, threaded_targets, is_split_loop, interior, join_out, callee_out,
                                    )?;
                                    let n = parse_call_tree(
                                        func, cur, no.0, depth + 1, predecessors, needs_safepoint, costs,
                                        block_phis, copies, threaded_targets, is_split_loop, interior, join_out, callee_out,
                                    )?;
                                    Some(CallSelectTree::Split { blk: cur, cond_reg: condition, yes: Box::new(y), no: Box::new(n) })
                                }
                                _ => None,
                            }
                        }

                        let mut interior = Vec::new();
                        let mut join_opt = None;
                        let mut callee_opt = None;
                        let y_tree = parse_call_tree(
                            func, b_idx, yes.0, 0, &predecessors, &needs_safepoint, &costs,
                            &block_phis, &copies, &threaded_targets, &is_split_loop, &mut interior, &mut join_opt, &mut callee_opt,
                        )?;
                        let n_tree = parse_call_tree(
                            func, b_idx, no.0, 0, &predecessors, &needs_safepoint, &costs,
                            &block_phis, &copies, &threaded_targets, &is_split_loop, &mut interior, &mut join_opt, &mut callee_opt,
                        )?;
                        let join = join_opt?;
                        let (callee_name, arity, arm_cost) = callee_opt?;
                        if block_phis[join.0].len() != 1 {
                            return None;
                        }
                        let (phi_dest, ref phi_srcs) = block_phis[join.0][0];
                        if ephemeral_packed_regs.contains(&phi_dest) {
                            return None;
                        }
                        let mut arm_list: Vec<(usize, Vec<Reg>, Reg)> = Vec::new();
                        fn collect_arms(t: &CallSelectTree, out: &mut Vec<(usize, Vec<Reg>, Reg)>) {
                            match t {
                                CallSelectTree::Arm { blk, arg_regs, dest_reg } => out.push((*blk, arg_regs.clone(), *dest_reg)),
                                CallSelectTree::Split { yes, no, .. } => { collect_arms(yes, out); collect_arms(no, out); }
                            }
                        }
                        collect_arms(&y_tree, &mut arm_list);
                        collect_arms(&n_tree, &mut arm_list);
                        if arm_list.len() != predecessors[join.0] || arm_list.len() < 2 {
                            return None;
                        }
                        for &(arm_b, _, d_r) in &arm_list {
                            if phi_srcs.iter().find(|&&(pb, _)| pb.0 == arm_b).map(|&(_, r)| r) != Some(d_r) {
                                return None;
                            }
                        }
                        let &leaf = functions.get(callee_name.as_str())?;
                        let l_cost = inline_leaf_cost(leaf, functions).filter(|&c| c <= inline_budget)?;
                        if !leaf_is_alloc_free(leaf, functions) {
                            return None;
                        }
                        // Check each parameter across all arms is 1-slot scalar or uniform-len packed binary (or binary handle).
                        let mut param_packed_lens: Vec<Option<usize>> = Vec::with_capacity(arity);
                        for pi in 0..arity {
                            let p_shape = &leaf.kinds[leaf.parameters[pi].0];
                            if *p_shape == ValueShape::Binary {
                                let first_p = ephemeral_packed_bins.get(&arm_list[0].1[pi]).map(|&(_, l)| l);
                                if let Some(blen) = first_p {
                                    if !arm_list.iter().all(|(_, a, _)| ephemeral_packed_bins.get(&a[pi]).map(|&(_, l)| l) == Some(blen)) {
                                        return None;
                                    }
                                    param_packed_lens.push(Some(blen));
                                } else {
                                    if arm_list.iter().any(|(_, a, _)| ephemeral_packed_bins.contains_key(&a[pi]) || regs[a[pi].0].len() != 1) {
                                        return None;
                                    }
                                    param_packed_lens.push(None);
                                }
                            } else if p_shape.is_copy_value() && ShapeLayout::of(p_shape).is_some_and(|l| l.slots.len() == 1) {
                                if arm_list.iter().any(|(_, a, _)| regs[a[pi].0].len() != 1) {
                                    return None;
                                }
                                param_packed_lens.push(None);
                            } else {
                                return None;
                            }
                        }

                        let mut carrier_regs: Vec<Reg> = Vec::with_capacity(arity);
                        for &cand in arm_list[0].1.iter().take(arity) {
                            if carrier_regs.contains(&cand) {
                                return None;
                            }
                            carrier_regs.push(cand);
                        }
                        Some((join, y_tree, n_tree, carrier_regs, param_packed_lens, leaf, l_cost, interior, arm_cost))
                    })() {
                        fn eval_call_tree_args(
                            t: &CallSelectTree,
                            func: &Function,
                            arity: usize,
                            builder: &mut FunctionBuilder,
                            regs: &mut [Vec<ClifVal>],
                            const_ints: &mut [Option<u64>],
                        ) -> Vec<ClifVal> {
                            match t {
                                CallSelectTree::Arm { arg_regs, .. } => {
                                    (0..arity).map(|pi| regs[arg_regs[pi].0][0]).collect()
                                }
                                CallSelectTree::Split { blk, cond_reg, yes, no } => {
                                    for op in &func.blocks[*blk].operations {
                                        match op {
                                            Op::Const { dest, value } => {
                                                let v = match value {
                                                    celc_mir::sum_layout::Value::U64(x) => { const_ints[dest.0] = Some(*x); builder.ins().iconst(types::I64, *x as i64) }
                                                    celc_mir::sum_layout::Value::I64(x) => { const_ints[dest.0] = Some(*x as u64); builder.ins().iconst(types::I64, *x) }
                                                    celc_mir::sum_layout::Value::Bool(x) => { const_ints[dest.0] = Some(u64::from(*x)); builder.ins().iconst(types::I8, i64::from(*x)) }
                                                    _ => unreachable!(),
                                                };
                                                regs[dest.0] = vec![v];
                                            }
                                            Op::Equal { dest, left, right } => {
                                                let eq = builder.ins().icmp(IntCC::Equal, regs[left.0][0], regs[right.0][0]);
                                                regs[dest.0] = vec![eq];
                                            }
                                            _ => unreachable!(),
                                        }
                                    }
                                    let cv = regs[cond_reg.0][0];
                                    let yv = eval_call_tree_args(yes, func, arity, builder, regs, const_ints);
                                    let nv = eval_call_tree_args(no, func, arity, builder, regs, const_ints);
                                    (0..arity).map(|pi| if yv[pi] == nv[pi] { yv[pi] } else { builder.ins().select(cv, yv[pi], nv[pi]) }).collect()
                                }
                            }
                        }
                        let arity = carrier_regs.len();
                        let y_args = eval_call_tree_args(&y_tree, func, arity, &mut builder, &mut regs, &mut const_ints);
                        let n_args = eval_call_tree_args(&n_tree, func, arity, &mut builder, &mut regs, &mut const_ints);
                        let selected_vals: Vec<ClifVal> = (0..arity)
                            .map(|pi| if y_args[pi] == n_args[pi] { y_args[pi] } else { builder.ins().select(cond, y_args[pi], n_args[pi]) })
                            .collect();
                        inline_budget -= l_cost;
                        admit_inline_frame(&mut builder, ctx_ptr, next_rem, fault_block, leaf, None, cached_inline_frame);

                        let mut saved_state = Vec::with_capacity(arity);
                        for pi in 0..arity {
                            let cr = carrier_regs[pi];
                            let sv_reg = regs[cr.0].clone();
                            let sv_const = const_ints[cr.0];
                            let sv_packed = ephemeral_packed_bins.remove(&cr);
                            let sv_hdr = entry_bin_hdrs.remove(&cr);
                            regs[cr.0] = vec![selected_vals[pi]];
                            const_ints[cr.0] = None;
                            if let Some(blen) = param_packed_lens[pi] {
                                ephemeral_packed_bins.insert(cr, (selected_vals[pi], blen));
                            }
                            saved_state.push((cr, sv_reg, sv_const, sv_packed, sv_hdr));
                        }
                        let mut sanitized_ranges = u64_ranges.clone();
                        for &cr in &carrier_regs {
                            if cr.0 < sanitized_ranges.regs.len() {
                                sanitized_ranges.regs[cr.0] = None;
                            }
                        }
                        let mut call_res_args = emit_inline_leaf(
                            &mut builder, leaf, &carrier_regs, &regs, &const_ints,
                            &sanitized_ranges, &entry_bin_hdrs, &ephemeral_packed_bins, functions,
                            next_rem, &mut next_inline_var, None,
                            ctx_ptr, fault_block, &mut helpers, host_calls, const_texts, const_bytes, clone_shapes,
                        )?;
                        for (cr, sv_reg, sv_const, sv_packed, sv_hdr) in saved_state {
                            regs[cr.0] = sv_reg;
                            const_ints[cr.0] = sv_const;
                            ephemeral_packed_bins.remove(&cr);
                            if let Some(p) = sv_packed {
                                ephemeral_packed_bins.insert(cr, p);
                            }
                            if let Some(h) = sv_hdr {
                                entry_bin_hdrs.insert(cr, h);
                            }
                        }
                        for b in interior_blks {
                            selected[b] = true;
                        }
                        if arm_cost_val > 0 {
                            let _ = helpers.safepoint.counter.subtract(&mut builder, arm_cost_val);
                        }
                        if let Some(info) = split_loops.get(&join.0) {
                            if rpo_pos[b_idx] >= rpo_pos[join.0] {
                                for &inv in &info.invariants {
                                    call_res_args.extend_from_slice(&regs[inv.0]);
                                }
                                let new_slice = helpers.safepoint.counter.subtract(&mut builder, costs[join.0]);
                                let need_sp = builder.ins().icmp_imm(IntCC::SignedLessThan, new_slice, 0);
                                builder.ins().brif(need_sp, info.outer_header, &call_res_args, info.inner_header, &call_res_args);
                                break 'emit_exit;
                            }
                        }
                        builder.ins().jump(mir_blocks[join.0], &call_res_args);
                        break 'emit_exit;
                    }
                    if let Some((join, mut args, interior, extra_cost)) = super::branches::select_diamond(
                        func, b_idx, *yes, *no, &predecessors, &needs_safepoint, &costs,
                        &block_phis, &copies, &threaded_targets, &is_split_loop, &safe_midpoint_ops, &mut const_ints,
                        &mut builder, cond, &mut regs, fault_block,
                    ) {
                        for b in interior {
                            selected[b] = true;
                        }
                        if let Some(cost_val) = extra_cost {
                            helpers.safepoint.counter.subtract_val(&mut builder, cost_val);
                        }
                        if let Some(info) = split_loops.get(&join.0) {
                            if rpo_pos[b_idx] >= rpo_pos[join.0] {
                                for &inv in &info.invariants {
                                    args.extend_from_slice(&regs[inv.0]);
                                }
                                let new_slice = helpers.safepoint.counter.subtract(&mut builder, costs[join.0]);
                                let need_sp = builder.ins().icmp_imm(IntCC::SignedLessThan, new_slice, 0);
                                builder.ins().brif(need_sp, info.outer_header, &args, info.inner_header, &args);
                                break 'emit_exit;
                            }
                        }
                        builder.ins().jump(mir_blocks[join.0], &args);
                        break 'emit_exit;
                    }
                }
                let yes_copy = copies.contains_key(&(b_idx, yes.0));
                let no_copy = copies.contains_key(&(b_idx, no.0));
                let yes_edge = yes_copy.then(|| builder.create_block());
                let no_edge = no_copy.then(|| builder.create_block());
                // Check if `condition` is `Equal(bool_reg, Bool(true/false))` or `Test(sum_reg, variant)` in this block.
                let mut bool_alias: Option<(Reg, bool)> = None;
                let mut test_tags: (Option<(Reg, u32)>, Option<(Reg, u32)>) = (None, None);
                for op in &mir_block.operations {
                    match op {
                        Op::Equal { dest, left, right } if dest == condition => {
                            if func.kinds[left.0] == ValueShape::Bool && const_ints[right.0].is_some() {
                                bool_alias = Some((*left, const_ints[right.0].unwrap() != 0));
                            } else if func.kinds[right.0] == ValueShape::Bool && const_ints[left.0].is_some() {
                                bool_alias = Some((*right, const_ints[left.0].unwrap() != 0));
                            }
                        }
                        Op::Test { dest, source, variant } if dest == condition => {
                            if let Some((tag, _)) = ShapeLayout::variant_info(&func.kinds[source.0], *variant) {
                                let is_two_variant = match &func.kinds[source.0] {
                                    ValueShape::Option(_) | ValueShape::Result(_, _) => true,
                                    ValueShape::Enum { variants, .. } => variants.len() == 2,
                                    _ => false,
                                };
                                test_tags.0 = Some((*source, tag));
                                if is_two_variant {
                                    test_tags.1 = Some((*source, 1 - tag));
                                }
                            }
                        }
                        _ => {}
                    }
                }
                let prev_cond_const = const_ints[condition.0];
                let prev_alias_const = bool_alias.map(|(r, _)| const_ints[r.0]);
                let (yes_block, yes_args) = match yes_edge {
                    Some(edge) => (edge, Vec::new()),
                    None => {
                        const_ints[condition.0] = Some(1);
                        if let Some((r, eq_true)) = bool_alias {
                            const_ints[r.0] = Some(u64::from(eq_true));
                        }
                        let res = resolve_const_jump(func, &costs, &block_phis, &cross_block_uses, b_idx, yes.0, &const_ints, test_tags.0);
                        const_ints[condition.0] = prev_cond_const;
                        if let Some((r, _)) = bool_alias {
                            const_ints[r.0] = prev_alias_const.unwrap();
                        }
                        if let Some(threaded) = res {
                            { threaded_targets[threaded] = true; (mir_blocks[threaded], Vec::new()) }
                        } else {
                            (mir_blocks[yes.0], emit_phi_args(&mut builder, &mut helpers, yes.0, &regs, clone_shapes)?)
                        }
                    }
                };
                let (no_block, no_args) = match no_edge {
                    Some(edge) => (edge, Vec::new()),
                    None => {
                        const_ints[condition.0] = Some(0);
                        if let Some((r, eq_true)) = bool_alias {
                            const_ints[r.0] = Some(u64::from(!eq_true));
                        }
                        let res = resolve_const_jump(func, &costs, &block_phis, &cross_block_uses, b_idx, no.0, &const_ints, test_tags.1);
                        const_ints[condition.0] = prev_cond_const;
                        if let Some((r, _)) = bool_alias {
                            const_ints[r.0] = prev_alias_const.unwrap();
                        }
                        if let Some(threaded) = res {
                            { threaded_targets[threaded] = true; (mir_blocks[threaded], Vec::new()) }
                        } else {
                            (mir_blocks[no.0], emit_phi_args(&mut builder, &mut helpers, no.0, &regs, clone_shapes)?)
                        }
                    }
                };
                builder.ins().brif(cond, yes_block, &yes_args, no_block, &no_args);
                if let Some(edge) = yes_edge {
                    builder.switch_to_block(edge);
                    let args = emit_phi_args(&mut builder, &mut helpers, yes.0, &regs, clone_shapes)?;
                    builder.ins().jump(mir_blocks[yes.0], &args);
                }
                if let Some(edge) = no_edge {
                    builder.switch_to_block(edge);
                    let args = emit_phi_args(&mut builder, &mut helpers, no.0, &regs, clone_shapes)?;
                    builder.ins().jump(mir_blocks[no.0], &args);
                }
            }
            Some(Exit::Return(reg)) => {
                if let Some((saved_var, saved_cons_var)) = heap_rewind_var {
                    let saved = builder.use_var(saved_var);
                    let saved_cons = builder.use_var(saved_cons_var);
                    helpers.call_heap_rewind(&mut builder, &[ctx_ptr, saved, saved_cons]);
                }
                if let Some((_, _, elem_slots, _, scratch_slot, _, _, _, _)) = &local_scratch_vec {
                    let h = builder.ins().stack_load(types::I64, *scratch_slot, 0);
                    let s = builder.ins().iconst(types::I32, i64::from(*elem_slots));
                    builder.ins().store(MemFlags::trusted(), h, ctx_ptr, OFF_SCRATCH_VEC_HANDLE);
                    builder.ins().store(MemFlags::trusted(), s, ctx_ptr, OFF_SCRATCH_VEC_SLOTS);
                }
                if let Some((_, _, elem_slots, _, scratch_slot, _, _, _, _)) = extra_cached_vecs.first() {
                    let h = builder.ins().stack_load(types::I64, *scratch_slot, 0);
                    let valid = builder.ins().icmp_imm(IntCC::NotEqual, h, -1);
                    let save_blk = builder.create_block();
                    let cont_blk = builder.create_block();
                    builder.ins().brif(valid, save_blk, &[], cont_blk, &[]);
                    builder.switch_to_block(save_blk);
                    let s = builder.ins().iconst(types::I32, i64::from(*elem_slots));
                    builder.ins().store(MemFlags::trusted(), h, ctx_ptr, OFF_SCRATCH_VEC_HANDLE2);
                    builder.ins().store(MemFlags::trusted(), s, ctx_ptr, OFF_SCRATCH_VEC_SLOTS2);
                    builder.ins().jump(cont_blk, &[]);
                    builder.switch_to_block(cont_blk);
                }
                if let Some(saved_text_var) = text_rewind_var {
                    let saved_text = builder.use_var(saved_text_var);
                    helpers.call_text_rewind(&mut builder, &[ctx_ptr, saved_text]);
                }
                if let Some((saved_bin_var, saved_vm_var, saved_heap_var)) = binary_rewind_var {
                    let saved_bin = builder.use_var(saved_bin_var);
                    let saved_vm = builder.use_var(saved_vm_var);
                    let saved_heap = builder.use_var(saved_heap_var);
                    helpers.call_binary_rewind(&mut builder, &[ctx_ptr, saved_bin, saved_vm, saved_heap]);
                }
                fuel.write_abi(&mut builder, ctx_ptr);
                if keep_frame_live { release_frame(&mut builder, ctx_ptr, func); }
                let ok = builder.ins().iconst(types::I8, 0);
                match return_abi {
                    ReturnAbi::Word => { builder.ins().return_(&[ok, regs[reg.0][0]]); }
                    ReturnAbi::ByteAndWord => {
                        let byte = builder.ins().uextend(types::I16, regs[reg.0][0]);
                        builder.ins().return_(&[byte, regs[reg.0][1]]);
                    }
                    ReturnAbi::Scratch => {
                        store_slots(&mut builder, ctx_ptr, OFF_RET_SLOTS, &regs[reg.0], &result_slots);
                        builder.ins().return_(&[ok]);
                    }
                }
            }
            Some(Exit::ReturnUnit) => {
                if let Some((saved_var, saved_cons_var)) = heap_rewind_var {
                    let saved = builder.use_var(saved_var);
                    let saved_cons = builder.use_var(saved_cons_var);
                    helpers.call_heap_rewind(&mut builder, &[ctx_ptr, saved, saved_cons]);
                }
                if let Some((_, _, elem_slots, _, scratch_slot, _, _, _, _)) = &local_scratch_vec {
                    let h = builder.ins().stack_load(types::I64, *scratch_slot, 0);
                    let s = builder.ins().iconst(types::I32, i64::from(*elem_slots));
                    builder.ins().store(MemFlags::trusted(), h, ctx_ptr, OFF_SCRATCH_VEC_HANDLE);
                    builder.ins().store(MemFlags::trusted(), s, ctx_ptr, OFF_SCRATCH_VEC_SLOTS);
                }
                if let Some((_, _, elem_slots, _, scratch_slot, _, _, _, _)) = extra_cached_vecs.first() {
                    let h = builder.ins().stack_load(types::I64, *scratch_slot, 0);
                    let valid = builder.ins().icmp_imm(IntCC::NotEqual, h, -1);
                    let save_blk = builder.create_block();
                    let cont_blk = builder.create_block();
                    builder.ins().brif(valid, save_blk, &[], cont_blk, &[]);
                    builder.switch_to_block(save_blk);
                    let s = builder.ins().iconst(types::I32, i64::from(*elem_slots));
                    builder.ins().store(MemFlags::trusted(), h, ctx_ptr, OFF_SCRATCH_VEC_HANDLE2);
                    builder.ins().store(MemFlags::trusted(), s, ctx_ptr, OFF_SCRATCH_VEC_SLOTS2);
                    builder.ins().jump(cont_blk, &[]);
                    builder.switch_to_block(cont_blk);
                }
                if let Some(saved_text_var) = text_rewind_var {
                    let saved_text = builder.use_var(saved_text_var);
                    helpers.call_text_rewind(&mut builder, &[ctx_ptr, saved_text]);
                }
                if let Some((saved_bin_var, saved_vm_var, saved_heap_var)) = binary_rewind_var {
                    let saved_bin = builder.use_var(saved_bin_var);
                    let saved_vm = builder.use_var(saved_vm_var);
                    let saved_heap = builder.use_var(saved_heap_var);
                    helpers.call_binary_rewind(&mut builder, &[ctx_ptr, saved_bin, saved_vm, saved_heap]);
                }
                fuel.write_abi(&mut builder, ctx_ptr);
                if keep_frame_live { release_frame(&mut builder, ctx_ptr, func); }
                let ok = builder.ins().iconst(types::I8, 0);
                builder.ins().return_(&[ok]);
            }
            Some(Exit::ReturnCaptured { reply, values }) => {
                if let Some((saved_var, saved_cons_var)) = heap_rewind_var {
                    let saved = builder.use_var(saved_var);
                    let saved_cons = builder.use_var(saved_cons_var);
                    helpers.call_heap_rewind(&mut builder, &[ctx_ptr, saved, saved_cons]);
                }
                if let Some((_, _, elem_slots, _, scratch_slot, _, _, _, _)) = &local_scratch_vec {
                    let h = builder.ins().stack_load(types::I64, *scratch_slot, 0);
                    let s = builder.ins().iconst(types::I32, i64::from(*elem_slots));
                    builder.ins().store(MemFlags::trusted(), h, ctx_ptr, OFF_SCRATCH_VEC_HANDLE);
                    builder.ins().store(MemFlags::trusted(), s, ctx_ptr, OFF_SCRATCH_VEC_SLOTS);
                }
                if let Some((_, _, elem_slots, _, scratch_slot, _, _, _, _)) = extra_cached_vecs.first() {
                    let h = builder.ins().stack_load(types::I64, *scratch_slot, 0);
                    let valid = builder.ins().icmp_imm(IntCC::NotEqual, h, -1);
                    let save_blk = builder.create_block();
                    let cont_blk = builder.create_block();
                    builder.ins().brif(valid, save_blk, &[], cont_blk, &[]);
                    builder.switch_to_block(save_blk);
                    let s = builder.ins().iconst(types::I32, i64::from(*elem_slots));
                    builder.ins().store(MemFlags::trusted(), h, ctx_ptr, OFF_SCRATCH_VEC_HANDLE2);
                    builder.ins().store(MemFlags::trusted(), s, ctx_ptr, OFF_SCRATCH_VEC_SLOTS2);
                    builder.ins().jump(cont_blk, &[]);
                    builder.switch_to_block(cont_blk);
                }
                if let Some(saved_text_var) = text_rewind_var {
                    let saved_text = builder.use_var(saved_text_var);
                    helpers.call_text_rewind(&mut builder, &[ctx_ptr, saved_text]);
                }
                if let Some((saved_bin_var, saved_vm_var, saved_heap_var)) = binary_rewind_var {
                    let saved_bin = builder.use_var(saved_bin_var);
                    let saved_vm = builder.use_var(saved_vm_var);
                    let saved_heap = builder.use_var(saved_heap_var);
                    helpers.call_binary_rewind(&mut builder, &[ctx_ptr, saved_bin, saved_vm, saved_heap]);
                }
                if !values.is_empty() {
                    let cap_ptr_ty = builder.func.dfg.value_type(ctx_ptr);
                    let cap_ptr = builder.ins().load(cap_ptr_ty, MemFlags::trusted(), ctx_ptr, super::OFF_CAPTURED_SLOTS_PTR);
                    let mut byte_off: i32 = 0;
                    for (cap_idx, vreg) in values.iter().enumerate() {
                        let cap_shape = &func.captures[cap_idx];
                        let cap_layout = ShapeLayout::of(cap_shape).ok_or_else(|| "unsupported capture layout".to_owned())?;
                        for (&val_clif, &ty) in regs[vreg.0].iter().zip(&cap_layout.slots) {
                            let raw = pack_slot_to_i64(&mut builder, val_clif, ty);
                            builder.ins().store(MemFlags::trusted(), raw, cap_ptr, byte_off);
                            byte_off += 8;
                        }
                    }
                }
                fuel.write_abi(&mut builder, ctx_ptr);
                if keep_frame_live { release_frame(&mut builder, ctx_ptr, func); }
                let ok = builder.ins().iconst(types::I8, 0);
                if let Some(reg) = reply {
                    match return_abi {
                        ReturnAbi::Word => { builder.ins().return_(&[ok, regs[reg.0][0]]); }
                        ReturnAbi::ByteAndWord => {
                            let byte = builder.ins().uextend(types::I16, regs[reg.0][0]);
                            builder.ins().return_(&[byte, regs[reg.0][1]]);
                        }
                        ReturnAbi::Scratch => {
                            store_slots(&mut builder, ctx_ptr, OFF_RET_SLOTS, &regs[reg.0], &result_slots);
                            builder.ins().return_(&[ok]);
                        }
                    }
                } else {
                    builder.ins().return_(&[ok]);
                }
            }
            Some(Exit::Trap) => {
                let code = builder.ins().iconst(types::I8, i64::from(FAULT_TRAP));
                builder.ins().jump(op_fault_block, &[code]);
            }
            other => return Err(format!("unsupported exit in Cranelift JIT: {other:?}")),
        }
        }
        if let (Some(fb), Some(ft_mir)) = (local_fb, mir_block.fault_target) {
            let mut fb_has_pred = false;
            let mut cur_scan = Some(body_block);
            while let Some(scan_blk) = cur_scan {
                for inst in builder.func.layout.block_insts(scan_blk) {
                    if builder.func.dfg.insts[inst]
                        .branch_destination(&builder.func.dfg.jump_tables)
                        .iter()
                        .any(|bc| bc.block(&builder.func.dfg.value_lists) == fb)
                    {
                        fb_has_pred = true;
                        break;
                    }
                }
                if fb_has_pred {
                    break;
                }
                cur_scan = builder.func.layout.next_block(scan_blk);
            }
            if fb_has_pred {
                let catch_jump_blk = builder.create_block();
                builder.set_cold_block(catch_jump_blk);
                builder.switch_to_block(fb);
                let code = builder.block_params(fb)[0];
                let cls_call = helpers.call_classify_fault(&mut builder, &[ctx_ptr, code]);
                let catchable = builder.inst_results(cls_call)[0];
                builder.ins().brif(catchable, catch_jump_blk, &[], fault_block, &[code]);

                builder.switch_to_block(catch_jump_blk);
                let args = emit_phi_args(&mut builder, &mut helpers, ft_mir.0, &regs, clone_shapes)?;
                builder.ins().jump(mir_blocks[ft_mir.0], &args);
            }
        }
    }

    builder.seal_all_blocks();
    builder.finalize();
    let _ = helpers;

    // The JIT allocator normally uses the minimum function alignment (one
    // byte on x64). Respect the ISA's preferred alignment for hot callees
    // so compiling a smaller call graph doesn't arbitrarily shift them.
    ctx.compile(module.isa(), &mut Default::default())
        .map_err(|e| format!("compile {}: {e:?}", func.name))?;
    let code = ctx.compiled_code().expect("compiled function");
    // Cranelift reports spills and clobbered registers. Additional space can
    // be reserved for outgoing argument slots, the linkage area and alignment.
    let max_params = ctx.func.dfg.signatures.values().map(|sig| sig.params.len()).max().unwrap_or(0);
    let linkage = if cfg!(any(target_arch = "x86_64", target_arch = "aarch64")) { 64 } else { 256 };
    let frame_bytes = code.frame_size as usize + max_params * 8 + linkage;
    let alignment = code.buffer.alignment.max(module.isa().function_alignment().preferred);
    if let Some(st) = jit_stats.as_ref() {
        st.emit(&func.name, code.code_buffer().len());
    }
    module.define_function_bytes(func_id, &ctx.func, alignment.into(), code.code_buffer(), code.buffer.relocs())
        .map_err(|e| format!("define {}: {e}", func.name))?;
    module.clear_context(ctx);
    Ok(frame_bytes)
}

struct BinarySlicePlan {
    ephemeral: std::collections::HashSet<(usize, usize)>,
    moved: std::collections::HashSet<(usize, usize)>,
}

fn collect_exit_binary_reads(func: &Function, exit: &Option<Exit>, out: &mut Vec<Reg>) {
    match exit {
        Some(Exit::Return(r)) if !func.kinds[r.0].is_copy_value() => out.push(*r),
        Some(Exit::ReturnCaptured { reply, values }) => {
            for r in reply.iter().chain(values) {
                if !func.kinds[r.0].is_copy_value() { out.push(*r); }
            }
        }
        _ => {}
    }
}

fn min_fault_edge_ready_op(func: &Function, b_idx: usize, ft_idx: usize) -> usize {
    let block = &func.blocks[b_idx];
    let first_catchable = block
        .operations
        .iter()
        .position(celc_mir::nested::op_may_catchably_fault)
        .unwrap_or(block.operations.len());
    if first_catchable == 0 {
        return 0;
    }
    let mut def_at: HashMap<Reg, usize> = HashMap::new();
    for (oi, op) in block.operations[..first_catchable].iter().enumerate() {
        if matches!(op, Op::Phi { .. }) {
            continue;
        }
        for d in celc_mir::nested::defined_register_iter(op) {
            def_at.insert(d, oi);
        }
    }
    if def_at.is_empty() {
        return 0;
    }
    let nb = func.blocks.len();
    let mut ft_reach = vec![false; nb];
    if ft_idx < nb {
        let mut stack = vec![ft_idx];
        while let Some(cur) = stack.pop() {
            if ft_reach[cur] {
                continue;
            }
            ft_reach[cur] = true;
            match &func.blocks[cur].exit {
                Some(Exit::Jump(t)) if t.0 < nb => stack.push(t.0),
                Some(Exit::Branch { yes, no, .. }) => {
                    if yes.0 < nb {
                        stack.push(yes.0);
                    }
                    if no.0 < nb && no.0 != yes.0 {
                        stack.push(no.0);
                    }
                }
                _ => {}
            }
            if let Some(ft2) = func.blocks[cur].fault_target {
                if ft2.0 < nb {
                    stack.push(ft2.0);
                }
            }
        }
    }
    let mut need_after = 0usize;
    let mut mark = |r: Reg| {
        if let Some(&oi) = def_at.get(&r) {
            need_after = need_after.max(oi + 1);
        }
    };
    for (other_b, oblk) in func.blocks.iter().enumerate() {
        if !ft_reach[other_b] {
            continue;
        }
        if other_b == b_idx {
            for op in &oblk.operations {
                if let Op::Phi { sources, .. } = op {
                    for &(pred, r) in sources {
                        if pred.0 != b_idx {
                            mark(r);
                        }
                    }
                }
            }
            continue;
        }
        for op in &oblk.operations {
            match op {
                Op::Phi { sources, .. } => {
                    for &(pred, r) in sources {
                        if pred.0 != b_idx || other_b == ft_idx {
                            mark(r);
                        }
                    }
                }
                _ => {
                    for r in celc_mir::nested::operand_iter(op) {
                        mark(r);
                    }
                }
            }
        }
        match &oblk.exit {
            Some(Exit::Return(r)) | Some(Exit::Branch { condition: r, .. }) => mark(*r),
            Some(Exit::ReturnCaptured { reply, values }) => {
                for r in reply.iter().chain(values) {
                    mark(*r);
                }
            }
            _ => {}
        }
    }
    need_after.min(first_catchable)
}

fn analyze_binary_slices(func: &Function, elided_clones: &std::collections::HashSet<Reg>) -> BinarySlicePlan {
    use std::collections::HashSet;
    let mut plan = BinarySlicePlan {
        ephemeral: HashSet::new(),
        moved: HashSet::new(),
    };
    let has_binary_slice = func.blocks.iter().any(|b| {
        b.operations.iter().any(|op| {
            matches!(op, Op::Slice { source, .. } if func.kinds[source.0] == ValueShape::Binary)
        })
    });
    if !has_binary_slice {
        return plan;
    }

    // 1. Ephemeral Binary slices: dest is only used in the same block by Op::Len
    //    (or Op::Index before any mutation/call), never in any other block, Phi, or Exit.
    let mut reg_blocks: HashMap<Reg, HashSet<usize>> = HashMap::new();
    let mut exit_reads = Vec::new();
    for (b_idx, block) in func.blocks.iter().enumerate() {
        for op in &block.operations {
            for r in celc_mir::nested::operand_iter(op) {
                if func.kinds[r.0] == ValueShape::Binary {
                    reg_blocks.entry(r).or_default().insert(b_idx);
                }
            }
        }
        exit_reads.clear();
        collect_exit_binary_reads(func, &block.exit, &mut exit_reads);
        for &r in &exit_reads {
            reg_blocks.entry(r).or_default().insert(usize::MAX);
        }
    }

    // Lazily computed at most once per function in O(B * I) instead of O(B^3 * I^3) per slice.
    let mut multi_block_ephemeral_ok: Option<bool> = None;

    for (b_idx, block) in func.blocks.iter().enumerate() {
        for (op_idx, op) in block.operations.iter().enumerate() {
            let Op::Slice { dest, source, .. } = op else { continue; };
            if func.kinds[source.0] != ValueShape::Binary || func.kinds[dest.0] != ValueShape::Binary {
                continue;
            }
            let Some(used_in) = reg_blocks.get(dest) else {
                plan.ephemeral.insert((b_idx, op_idx));
                continue;
            };
            if used_in.contains(&usize::MAX) {
                continue;
            }
            if used_in.len() != 1 || !used_in.contains(&b_idx) {
                // Multi-block ephemeral slice: valid per-slice if `dest` is consumed only by
                // `Op::Len` / `Op::Index` and no operation reachable after `(b_idx, op_idx)`
                // (without re-entering `b_idx`) mutates `ctx.binaries`.
                let _ = &mut multi_block_ephemeral_ok;
                let uses_readonly = used_in.iter().all(|&ub| {
                    ub < func.blocks.len()
                        && func.blocks[ub].operations.iter().all(|uo| match uo {
                            Op::Len { source: us, .. } | Op::Index { source: us, .. }
                                if us == dest =>
                            {
                                true
                            }
                            _ => !celc_mir::nested::operand_iter(uo).any(|r| r == *dest),
                        })
                });
                if !uses_readonly {
                    continue;
                }
                let op_mutates_bins = |o: &Op| -> bool {
                    match o {
                        Op::BinaryNew { .. }
                        | Op::BinaryPush { .. }
                        | Op::BinaryConcat { .. }
                        | Op::Call { .. }
                        | Op::CallUnit { .. } => true,
                        Op::Clone { dest: cd, source: cs } => {
                            func.kinds[cs.0] == ValueShape::Binary && !elided_clones.contains(cd)
                        }
                        Op::Slice { dest: sd, source: ss, .. } => {
                            func.kinds[ss.0] == ValueShape::Binary
                                && func.kinds[sd.0] == ValueShape::Binary
                        }
                        _ => false,
                    }
                };
                if block.fault_target.is_some()
                    || block.operations[op_idx + 1..].iter().any(op_mutates_bins)
                {
                    continue;
                }
                let nb = func.blocks.len();
                let mut visited = vec![false; nb];
                let mut stack = Vec::new();
                let push_succs = |blk: &celc_mir::nested::BasicBlock, st: &mut Vec<usize>| {
                    match &blk.exit {
                        Some(Exit::Jump(t)) if t.0 < nb => st.push(t.0),
                        Some(Exit::Branch { yes, no, .. }) => {
                            if yes.0 < nb {
                                st.push(yes.0);
                            }
                            if no.0 < nb && no.0 != yes.0 {
                                st.push(no.0);
                            }
                        }
                        _ => {}
                    }
                    if let Some(ft) = blk.fault_target {
                        if ft.0 < nb {
                            st.push(ft.0);
                        }
                    }
                };
                push_succs(block, &mut stack);
                let mut safe_after = true;
                while let Some(rb) = stack.pop() {
                    if rb == b_idx {
                        safe_after = false;
                        break;
                    }
                    if visited[rb] {
                        continue;
                    }
                    visited[rb] = true;
                    if func.blocks[rb].operations.iter().any(op_mutates_bins) {
                        safe_after = false;
                        break;
                    }
                    push_succs(&func.blocks[rb], &mut stack);
                }
                if safe_after {
                    plan.ephemeral.insert((b_idx, op_idx));
                }
                continue;
            }
            let mut ok = true;
            let mut source_mutated = false;
            for later in &block.operations[op_idx + 1..] {
                match later {
                    Op::Len { source: s, .. } if s == dest => {}
                    Op::Index { source: s, .. } if s == dest => {
                        if source_mutated {
                            ok = false;
                            break;
                        }
                    }
                    _ => {
                        if celc_mir::nested::operand_iter(later).any(|r| r == *dest) {
                            ok = false;
                            break;
                        }
                        if matches!(
                            later,
                            Op::Slice { .. }
                                | Op::BinaryPush { .. }
                                | Op::BinaryConcat { .. }
                                | Op::Call { .. }
                                | Op::CallUnit { .. }
                        ) {
                            source_mutated = true;
                        }
                    }
                }
            }
            if ok {
                plan.ephemeral.insert((b_idx, op_idx));
            }
        }
    }

    // 2. Exact backward liveness for Binary registers.
    let n = func.blocks.len();
    let mut succs: Vec<Vec<usize>> = vec![Vec::new(); n];
    for (i, b) in func.blocks.iter().enumerate() {
        match b.exit {
            Some(Exit::Jump(t)) => succs[i].push(t.0),
            Some(Exit::Branch { yes, no, .. }) => {
                succs[i].push(yes.0);
                if no.0 != yes.0 { succs[i].push(no.0); }
            }
            _ => {}
        }
        if let Some(ft) = b.fault_target {
            if !succs[i].contains(&ft.0) {
                succs[i].push(ft.0);
            }
        }
    }
    let mut live_in: Vec<HashSet<Reg>> = vec![HashSet::new(); n];
    let mut live_out: Vec<HashSet<Reg>> = vec![HashSet::new(); n];
    let mut changed = true;
    while changed {
        changed = false;
        for b_idx in (0..n).rev() {
            let mut out_set: HashSet<Reg> = HashSet::new();
            for &s in &succs[b_idx] {
                for &r in &live_in[s] {
                    out_set.insert(r);
                }
                for op in &func.blocks[s].operations {
                    if let Op::Phi { dest, sources } = op {
                        if !func.kinds[dest.0].is_copy_value() {
                            for &(pred, reg) in sources {
                                if pred.0 == b_idx && !func.kinds[reg.0].is_copy_value() {
                                    out_set.insert(reg);
                                }
                            }
                        }
                    }
                }
            }
            let mut cur = out_set.clone();
            exit_reads.clear();
            collect_exit_binary_reads(func, &func.blocks[b_idx].exit, &mut exit_reads);
            for &r in &exit_reads { cur.insert(r); }
            for op in func.blocks[b_idx].operations.iter().rev() {
                if let Op::Phi { dest, .. } = op {
                    cur.remove(dest);
                    continue;
                }
                for d in celc_mir::nested::defined_register_iter(op) {
                    cur.remove(&d);
                }
                for r in celc_mir::nested::operand_iter(op) {
                    if !func.kinds[r.0].is_copy_value() { cur.insert(r); }
                }
            }
            if out_set != live_out[b_idx] || cur != live_in[b_idx] {
                live_out[b_idx] = out_set;
                live_in[b_idx] = cur;
                changed = true;
            }
        }
    }

    // 3. Unique ownership for Binary registers (gated by borrowed_params + FunctionAliasFacts).
    let alias_facts = celc_mir::alias_safety::FunctionAliasFacts::analyze(func);
    let mut unique: HashSet<Reg> = HashSet::new();
    for (idx, &p) in func.parameters.iter().enumerate() {
        if !func.is_param_borrowed(idx) && func.kinds[p.0] == ValueShape::Binary {
            unique.insert(p);
        }
    }
    let mut non_exclusive: HashSet<Reg> = HashSet::new();
    let mut phi_nodes: Vec<(Reg, Vec<Reg>)> = Vec::new();
    for (b_idx, block) in func.blocks.iter().enumerate() {
        for op in &block.operations {
            match op {
                Op::BinaryNew { dest }
                | Op::BinaryPush { dest, .. }
                | Op::BinaryConcat { dest, .. }
                | Op::Slice { dest, .. }
                | Op::Call { dest, .. }
                    if func.kinds[dest.0] == ValueShape::Binary =>
                {
                    unique.insert(*dest);
                }
                Op::Clone { dest, source } if func.kinds[dest.0] == ValueShape::Binary => {
                    if !elided_clones.contains(dest) {
                        unique.insert(*dest);
                    } else {
                        non_exclusive.insert(*dest);
                        non_exclusive.insert(*source);
                    }
                }
                Op::Phi { dest, sources } if func.kinds[dest.0] == ValueShape::Binary => {
                    let mut all_exclusive = true;
                    for &(pred, inc_reg) in sources {
                        if live_in[b_idx].contains(&inc_reg) {
                            all_exclusive = false;
                            break;
                        }
                        for &other_succ in &succs[pred.0] {
                            if other_succ != b_idx && live_in[other_succ].contains(&inc_reg) {
                                all_exclusive = false;
                                break;
                            }
                        }
                        if !all_exclusive { break; }
                    }
                    if all_exclusive {
                        phi_nodes.push((*dest, sources.iter().map(|&(_, r)| r).collect()));
                    } else {
                        non_exclusive.insert(*dest);
                    }
                }
                _ => {}
            }
        }
    }
    let mut phi_changed = true;
    while phi_changed {
        phi_changed = false;
        for (dest, incs) in &phi_nodes {
            if unique.contains(dest) || non_exclusive.contains(dest) { continue; }
            if incs.iter().all(|r| r == dest || (unique.contains(r) && !non_exclusive.contains(r))) {
                unique.insert(*dest);
                phi_changed = true;
            }
        }
    }
    for r in &non_exclusive {
        unique.remove(r);
    }

    // 4. Mark non-ephemeral Binary Op::Slice as moved if source is uniquely owned and alias-free after op_idx.
    let empty_pending = HashMap::new();
    for (b_idx, block) in func.blocks.iter().enumerate() {
        let mut live_after = live_out[b_idx].clone();
        exit_reads.clear();
        collect_exit_binary_reads(func, &block.exit, &mut exit_reads);
        for &r in &exit_reads { live_after.insert(r); }
        for (op_idx, op) in block.operations.iter().enumerate().rev() {
            for d in celc_mir::nested::defined_register_iter(op) {
                live_after.remove(&d);
            }
            if let Op::Slice { source, .. } = op {
                if func.kinds[source.0] == ValueShape::Binary
                    && !plan.ephemeral.contains(&(b_idx, op_idx))
                    && unique.contains(source)
                    && alias_facts.can_mutate_in_place(*source, &live_after, &empty_pending)
                {
                    plan.moved.insert((b_idx, op_idx));
                }
            }
            if !matches!(op, Op::Phi { .. }) {
                for r in celc_mir::nested::operand_iter(op) {
                    if !func.kinds[r.0].is_copy_value() { live_after.insert(r); }
                }
            }
        }
    }

    plan
}


#[cfg(test)]
mod fusion_regression_tests {
    use super::*;
    use crate::cranelift_jit::binary::{BinaryPool, CowBinary};

    fn lower_entry_plan(src: &str, entry: &str) -> celc_async_mir::owned::OwnedProgram {
        let ast = celc_parser::parse(src).expect("parse test cer");
        let typed = celc_async_mir::builtins::inject(&ast).expect("inject builtins");
        let mut specialized = celc_mir::monomorphize::nominal::prepare(&typed).expect("prepare nominals");
        specialized.items.retain(|item| {
            !matches!(item, celc_parser::Item::Function(f) if celc_async_mir::builtins::is_builtin(&f.name))
        });
        let prog = celc_async_mir::owned::lower_managed_program(&specialized, entry).expect("lower managed async");
        assert_eq!(prog.entry().segments().len(), 1, "expected table-point entry to lower into 1 managed segment");
        prog
    }

    #[test]
    fn wrapped_get_decode_inlines_and_fuses_u64() {
        let src = r#"
            __cel_mod_bench__decode_value(bytes: Binary): Result<u64, String> ->
                return case bytes of <<value:64/big>> -> Ok(value); _ -> Err("bad") end
            .
            __cel_mod_bench__row_value(row: Option<Binary>): Result<u64, String> ->
                return case row of Some(bytes) -> __cel_mod_bench__decode_value(bytes); None -> Err("missing") end
            .
            async entry(t: u64, ot: u64, k: Binary): Result<u64, String> ->
                ra = await std::table::get(t, clone(k)),
                a = __cel_mod_bench__row_value(ra?)?,
                rb = await std::ordered_set_table::get(ot, clone(k)),
                b = __cel_mod_bench__row_value(rb?)?,
                rc = await std::process_dict::get(k),
                c = __cel_mod_bench__row_value(rc?)?,
                return Ok(a + b + c)
            .
        "#;
        let prog = lower_entry_plan(src, "entry");
        let entry_fn = &prog.entry().segments()[0].function;
        let (get_map, unpack_map, _clones) = find_fused_get_unpack_u64(entry_fn);
        assert_eq!(get_map.len(), 3, "expected pdict + table + ordered_table get+unpack fusion");
        assert_eq!(unpack_map.len(), 3, "expected 3 fused BinaryUnpackU64 sites");
    }

    #[test]
    fn ordered_walk_phi_fuses_first_and_next_u64() {
        let src = r#"
            __cel_mod_bench__decode_value(bytes: Binary): Result<u64, String> ->
                return case bytes of <<value:64/big>> -> Ok(value); _ -> Err("bad") end
            .
            async entry(table: u64): Result<u64, String> ->
                row = (await std::ordered_set_table::first(table))?,
                sum: u64 = 0,
                while true {
                    case row of
                        Some(entry) -> begin
                            {key, bytes} = entry,
                            sum += __cel_mod_bench__decode_value(bytes)?,
                            row = (await std::ordered_set_table::next(table, key))?
                        end;
                        None -> begin return Ok(sum) end
                    end
                },
                return Ok(sum)
            .
        "#;
        let prog = lower_entry_plan(src, "entry");
        let entry_fn = &prog.entry().segments()[0].function;
        let plan = find_fused_ordered_walk_u64(entry_fn);
        assert_eq!(plan.group_count, 1, "expected 1 fused ordered walk group, mir={:#?}", entry_fn.blocks);
        assert_eq!(plan.call_map.len(), 2, "expected both OrderedFirst and OrderedNext fused");
        assert_eq!(plan.len_map.len(), 1, "expected value length fused");
        assert_eq!(plan.unpack_map.len(), 1, "expected value BinaryUnpackU64 fused");
    }

    #[test]
    fn ordered_walk_phi_fuses_last_and_prev_u64() {
        let src = r#"
            __cel_mod_bench__decode_value(bytes: Binary): Result<u64, String> ->
                return case bytes of <<value:64/big>> -> Ok(value); _ -> Err("bad") end
            .
            async entry(table: u64): Result<u64, String> ->
                row = (await std::ordered_set_table::last(table))?,
                sum: u64 = 0,
                while true {
                    case row of
                        Some(entry) -> begin
                            {key, bytes} = entry,
                            sum += __cel_mod_bench__decode_value(bytes)?,
                            row = (await std::ordered_set_table::prev(table, key))?
                        end;
                        None -> begin return Ok(sum) end
                    end
                },
                return Ok(sum)
            .
        "#;
        let prog = lower_entry_plan(src, "entry");
        let entry_fn = &prog.entry().segments()[0].function;
        let plan = find_fused_ordered_walk_u64(entry_fn);
        assert_eq!(plan.group_count, 1, "expected 1 fused reverse ordered walk group");
        assert_eq!(plan.call_map.len(), 2, "expected both OrderedLast and OrderedPrev fused");
        assert_eq!(plan.len_map.len(), 1, "expected reverse walk value length fused");
        assert_eq!(plan.unpack_map.len(), 1, "expected reverse walk BinaryUnpackU64 fused");
    }

    #[test]
    fn sum_rows_elides_index_and_binary_clones_for_readonly_unpack() {
        let src = r#"
            __cel_mod_bench__decode_value(bytes: Binary): Result<u64, String> ->
                return case bytes of <<value:64/big>> -> Ok(value); _ -> Err("bad") end
            .
            sum_rows(rows: Vec<{Binary, Binary}>): Result<u64, String> ->
                sum: u64 = 0,
                for row in rows {
                    {_, bytes} = row,
                    sum += __cel_mod_bench__decode_value(bytes)?
                },
                return Ok(sum)
            .
        "#;
        let ast = celc_parser::parse(src).expect("parse sum_rows");
        let lowered = celc_mir::nested::lower(&ast).expect("lower sum_rows");
        let funcs: HashMap<&str, &Function> = lowered.iter().map(|f| (f.name.as_str(), f)).collect();
        let sum_fn = funcs["sum_rows"];
        let elided = find_elided_clones(sum_fn, &funcs);
        let mut saw_index = false;
        for block in &sum_fn.blocks {
            for op in &block.operations {
                if let Op::Index { dest, source, .. } = op {
                    if matches!(sum_fn.kinds[source.0], ValueShape::Vector(_)) {
                        saw_index = true;
                        assert!(elided.contains(dest), "expected Vec Op::Index clone to be elided");
                    }
                }
            }
        }
        assert!(saw_index, "expected Vec Op::Index in sum_rows loop");
    }

    #[test]
    fn binary_pool_inline_pointers_stay_stable_across_chunk_growth() {
        let mut pool = BinaryPool::new();
        let mut ptrs = Vec::new();
        for i in 0u64..4096 {
            let view = CowBinary::from_slice(&i.to_be_bytes());
            pool.push(view);
            if matches!(i, 0 | 511 | 1023 | 1024 | 2048 | 4095) {
                ptrs.push((i as usize, pool[i as usize].as_slice().as_ptr()));
            }
        }
        pool.reserve(4096);
        for i in 4096u64..8192 {
            pool.push(CowBinary::from_slice(&i.to_be_bytes()));
        }
        for (idx, old_ptr) in ptrs {
            assert_eq!(pool[idx].as_slice().as_ptr(), old_ptr, "inline binary ptr relocated at idx {idx}");
            assert_eq!(pool[idx].as_slice(), &(idx as u64).to_be_bytes());
        }
    }
}
