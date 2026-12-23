//! Zero-fiber unboxed stackless Cranelift compilation & execution for C1M processes.
//!
//! Compiles spawned `.cer` process loops (`echo_loop`, stateful actors, `gen_server` loops)
//! directly into unboxed native Cranelift machine code that suspends and resumes on the
//! normal worker OS stack with **zero `corosensei` fiber stacks**, **zero `Value` boxing**,
//! and **zero `HashMap` or `Vec` allocations per message hop**.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Instant;

use celc_async_mir::owned::{OwnedPlan, SegmentExit};
use celc_mir::nested::{BasicBlock, Block as MirBlock, Exit, Function, Op, Reg};
use celc_mir::sum_layout::{FloatKind, FloatValue, SumVariant, Value, ValueShape, WideValue};
use celc_mir::vector_liveness::VectorPlan;
use celc_parser::wide::WideInt;
use cranelift_codegen::ir::condcodes::IntCC;
use cranelift_codegen::ir::{
    types, AbiParam, Block, FuncRef, InstBuilder, MemFlags, Signature, Value as ClifVal,
};
use cranelift_codegen::isa::CallConv;
use cranelift_codegen::Context;
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext, Switch, Variable};
use cranelift_jit::JITModule;
use cranelift_module::{FuncId, Linkage, Module};

use super::fuel_register::{self, Counter, MeteredImport};
use super::heap_cells::classify_heap_intrinsic;
use super::lower::{
    call_fault, call_function, charge_block, enter_frame, internal_signature, load_slot,
    reserve_frame, scalar_self_recursion, slot_base, start_scalar_tree, store_slot,
    RuntimeHelperIds, RuntimeHelperRefs,
};
use super::ops::{lower_clone_value, lower_op, pack_slot_to_i64, unpack_slot_from_i64};
use super::{
    binary, contains_carrier, create_jit_module, function_locally_eligible, has_carrier_abi,
    heap_cells, host_call, host_heap, is_heap_carrier, logical_frame_bytes, map,
    print_builtin_kind, slot_count, slots, stack, text, vec, Arena, ArenaVec, BorrowedText,
    ClonePlan, CodeMemory, JitContext, ShapeLayout, DUMMY_DEADLINE, FAULT_ARITHMETIC,
    FAULT_BRIDGE, FAULT_CANCELLED, FAULT_CODEC, FAULT_DEADLINE, FAULT_DEPTH, FAULT_HOST_CALL,
    FAULT_INVALID_VALUE, FAULT_MEMORY, FAULT_NONE, FAULT_OUTPUT, FAULT_TRAP, FAULT_WRONG_VARIANT,
    FUEL_SLICE, OFF_ARG_SLOTS, OFF_FAULT, OFF_PROC_ALLOW_YIELD, OFF_PROC_CKPT_LEN,
    OFF_PROC_CKPT_PTR, OFF_PROC_RESUME_SITE, OFF_RET_SLOTS, STATUS_PROC_PARKED,
    STATUS_PROC_YIELDED,
};
use crate::eval::Error as EvalError;
use crate::owned_async::DirectSendHost;
use crate::Fault;

type StacklessTrampoline = unsafe extern "C" fn(*mut JitContext<'_>, u64) -> i32;

/// Returns `true` iff every flattened slot of `shape` is pure self-contained bits
/// (zero pointers, zero `JitContext` pool handles, trivial copy/drop).
pub(crate) fn is_self_contained_flat_shape(shape: &ValueShape) -> bool {
    if is_heap_carrier(shape) || ShapeLayout::of(shape).is_none() {
        return false;
    }
    match shape {
        ValueShape::I64
        | ValueShape::U64
        | ValueShape::Wide(_)
        | ValueShape::Narrow(_)
        | ValueShape::Bool
        | ValueShape::Char
        | ValueShape::Atom
        | ValueShape::Float(_) => true,
        ValueShape::Struct { fields, .. } => {
            fields.iter().all(|(_, fs)| is_self_contained_flat_shape(fs))
        }
        ValueShape::Option(inner) => is_self_contained_flat_shape(inner),
        ValueShape::Result(ok, err) => {
            is_self_contained_flat_shape(ok) && is_self_contained_flat_shape(err)
        }
        ValueShape::Enum { variants, .. } => variants
            .iter()
            .all(|(_, ps)| ps.as_ref().is_none_or(is_self_contained_flat_shape)),
        _ => false,
    }
}

#[inline]
fn is_suspending_call_name(name: &str) -> bool {
    if let Some(callee) = celc_async_mir::owned::inline_proc_callee(name) {
        if celc_async_mir::owned::is_suspending_proc_callee(callee) {
            return true;
        }
    }
    if let Some(p4) = celc_async_mir::owned::inline_packet4_callee(name) {
        if p4 == celc_async_mir::builtins::SLEEP_MS {
            return true;
        }
    }
    false
}

#[derive(Clone)]
pub(crate) struct StacklessProcEntry {
    trampoline: StacklessTrampoline,
    pub(crate) param_words: usize,
    pub(crate) max_ckpt_words: usize,
    pub(crate) param_shapes: Vec<ValueShape>,
    frame_bytes: usize,
    acyclic_stack_ok: bool,
    native_stack: Arc<stack::StackPlan>,
}

pub(crate) struct StacklessProcTable {
    _module: CodeMemory,
    scratch: slots::ScratchLayout,
    const_texts: Vec<String>,
    const_bytes: Vec<Arc<[u8]>>,
    #[allow(clippy::vec_box)]
    _dispatch_tables: Vec<Box<super::branches::DispatchTable>>,
    clone_plans: Vec<ClonePlan>,
    host_heap_ops: host_heap::Operations,
    host_calls: host_call::Calls,
    pub(crate) closure_total_words: Option<usize>,
    variants: Vec<Option<StacklessProcEntry>>,
}

unsafe impl Send for StacklessProcTable {}
unsafe impl Sync for StacklessProcTable {}

impl StacklessProcTable {
    #[inline]
    pub(crate) fn entry_for_variant(&self, variant_tag: u32) -> Option<&StacklessProcEntry> {
        self.variants.get(variant_tag as usize)?.as_ref()
    }

    pub(crate) fn try_compile(plan: &OwnedPlan) -> Option<Arc<Self>> {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| Self::compile_inner(plan).ok()))
            .ok()
            .flatten()
            .flatten()
            .map(Arc::new)
    }

    fn compile_inner(plan: &OwnedPlan) -> Result<Option<Self>, String> {
        if plan.segments().len() != 1
            || !matches!(plan.segments()[0].exit, SegmentExit::Complete)
        {
            return Ok(None);
        }
        let seg_fn = &plan.segments()[0].function;
        if (plan.name() != celc_actor::proc_lower::RUN_SPAWNED_ENTRY
            && seg_fn.name != celc_actor::proc_lower::RUN_SPAWNED_ENTRY)
            || seg_fn.parameters.len() != 1
        {
            return Ok(None);
        }
        let closure_shape = &seg_fn.signature.parameters[0];
        let ValueShape::Enum { variants, .. } = closure_shape else {
            return Ok(None);
        };
        if variants.is_empty() {
            return Ok(None);
        }
        let closure_total_words =
            is_self_contained_flat_shape(closure_shape).then(|| slot_count(closure_shape)).flatten();

        let helpers_by_name: HashMap<&str, &Function> = plan
            .helpers()
            .iter()
            .filter(|f| !host_call::recognizes(&f.name) && print_builtin_kind(&f.name).is_none())
            .map(|f| (f.name.as_str(), f))
            .collect();

        let variant_targets = extract_spawn_variant_targets(seg_fn, variants, &helpers_by_name);
        if variant_targets.iter().all(Option::is_none) {
            return Ok(None);
        }

        // Compute which helpers in `plan` can suspend (`reaches_suspend`).
        let mut reaches_suspend: HashSet<&str> = HashSet::new();
        for (&fname, &func) in &helpers_by_name {
            let direct = func.blocks.iter().flat_map(|b| &b.operations).any(|op| match op {
                Op::Call { name, .. } | Op::CallUnit { name, .. } => is_suspending_call_name(name),
                _ => false,
            });
            if direct {
                reaches_suspend.insert(fname);
            }
        }
        let mut changed = true;
        while changed {
            changed = false;
            for (&fname, &func) in &helpers_by_name {
                if reaches_suspend.contains(fname) {
                    continue;
                }
                let calls_susp = func.blocks.iter().flat_map(|b| &b.operations).any(|op| match op {
                    Op::Call { name, .. } | Op::CallUnit { name, .. } => {
                        reaches_suspend.contains(name.as_str())
                    }
                    _ => false,
                });
                if calls_susp {
                    reaches_suspend.insert(fname);
                    changed = true;
                }
            }
        }

        // Build inlined top-level MIR functions for each candidate variant, and collect
        // all non-suspending helper functions they call.
        let mut inlined_variants: Vec<Option<Function>> = vec![None; variants.len()];
        let mut needed_helpers: HashMap<&str, &Function> = HashMap::new();
        let mut helper_edges: HashMap<&str, Vec<String>> = HashMap::new();
        let mut any_eligible = false;

        for (tag, target_opt) in variant_targets.iter().enumerate() {
            let Some(target_name) = target_opt else {
                continue;
            };
            let Some(&target_fn) = helpers_by_name.get(target_name.as_str()) else {
                continue;
            };
            let Some(inlined) =
                build_inlined_stackless_mir(tag, target_fn, &helpers_by_name, &reaches_suspend)
            else {
                continue;
            };
            // Verify all remaining helper calls inside `inlined` are eligible for native Cranelift JIT.
            let Some(callees) = collect_stackless_callees(&inlined) else {
                continue;
            };
            let mut helpers_ok = true;
            let mut pending: Vec<String> = callees;
            let mut local_seen: HashSet<String> = HashSet::new();
            while let Some(hname_owned) = pending.pop() {
                if !local_seen.insert(hname_owned.clone()) {
                    continue;
                }
                if reaches_suspend.contains(hname_owned.as_str()) {
                    helpers_ok = false;
                    break;
                }
                let Some(&hfn) = helpers_by_name.get(hname_owned.as_str()) else {
                    helpers_ok = false;
                    break;
                };
                if has_carrier_abi(hfn) {
                    helpers_ok = false;
                    break;
                }
                let Some(sub_callees) = function_locally_eligible(hfn) else {
                    helpers_ok = false;
                    break;
                };
                for sc in &sub_callees {
                    pending.push(sc.clone());
                }
                let hkey = hfn.name.as_str();
                needed_helpers.insert(hkey, hfn);
                helper_edges.insert(hkey, sub_callees);
            }
            if !helpers_ok {
                continue;
            }
            inlined_variants[tag] = Some(inlined);
            any_eligible = true;
        }

        if !any_eligible {
            return Ok(None);
        }

        // Compile all needed non-suspending helpers + all eligible stackless variant entries
        // into one unified `JITModule`.
        let mut memory = create_jit_module()?;
        let module = memory.0.as_mut().unwrap();
        let ptr_ty = module.target_config().pointer_type();
        let mut helper_ids = RuntimeHelperIds::new(ptr_ty);
        let mut fn_ctx = FunctionBuilderContext::new();
        let mut ctx = module.make_context();

        let mut helper_names: Vec<&str> = needed_helpers.keys().copied().collect();
        helper_names.sort_unstable();

        let mut internal_ids: HashMap<String, FuncId> = HashMap::with_capacity(helper_names.len());
        for &hname in &helper_names {
            let hfn = needed_helpers[hname];
            let sig = internal_signature(module, hfn)?;
            let id = module
                .declare_function(&format!("__cel_ps_h_{hname}"), Linkage::Local, &sig)
                .map_err(|e| format!("declare helper {hname}: {e}"))?;
            internal_ids.insert(hname.to_string(), id);
        }

        let mut const_texts = Vec::new();
        let mut const_bytes = Vec::new();
        let mut dispatch_tables = Vec::new();
        let mut clone_shapes: Vec<ValueShape> = Vec::new();
        let mut host_calls = host_call::Calls::default();
        let mut host_heap_ops = host_heap::Operations::default();
        let empty_set: HashSet<&str> = HashSet::new();

        let use_host_cells = needed_helpers
            .values()
            .copied()
            .chain(inlined_variants.iter().filter_map(Option::as_ref))
            .any(|function| {
                function
                    .blocks
                    .iter()
                    .flat_map(|b| &b.operations)
                    .any(|op| match op {
                        Op::Call { dest, name, args } if host_call::recognizes(name) => {
                            args.iter().any(|a| contains_carrier(&function.kinds[a.0]))
                                || contains_carrier(&function.kinds[dest.0])
                        }
                        Op::CallUnit { name, args } if host_call::recognizes(name) => {
                            args.iter().any(|a| contains_carrier(&function.kinds[a.0]))
                        }
                        _ => false,
                    })
            });

        let mut frame_sizes: HashMap<&str, usize> = HashMap::new();
        for &hname in &helper_names {
            let hfn = needed_helpers[hname];
            let id = internal_ids[hname];
            let needs_tramp = helper_edges.get(hname).is_some_and(|e| !e.is_empty());
            let tramp_id = if needs_tramp {
                Some(super::lower::compile_trampoline(module, &mut ctx, hfn, id)?)
            } else {
                None
            };
            let fb = super::lower::compile_function(
                module,
                &mut ctx,
                hfn,
                id,
                tramp_id,
                &internal_ids,
                &needed_helpers,
                &empty_set,
                &empty_set,
                &mut helper_ids,
                &mut fn_ctx,
                &mut const_texts,
                &mut const_bytes,
                &mut dispatch_tables,
                &mut clone_shapes,
                use_host_cells.then_some(&mut host_heap_ops),
                &mut host_calls,
                None,
            )?;
            frame_sizes.insert(hname, fb);
        }

        struct PendingVariant {
            tag: usize,
            tramp_id: FuncId,
            param_words: usize,
            max_ckpt_words: usize,
            param_shapes: Vec<ValueShape>,
            frame_bytes: usize,
            callees: Vec<String>,
            stack_bytes: usize,
        }
        let mut compiled_variants: Vec<PendingVariant> = Vec::new();

        for (tag, fn_opt) in inlined_variants.iter().enumerate() {
            let Some(vfn) = fn_opt else {
                continue;
            };
            let Some(callees) = collect_stackless_callees(vfn) else {
                continue;
            };
            if let Some((tramp_id, param_words, max_ckpt_words, stack_bytes)) =
                compile_stackless_variant_fn(
                    module,
                    &mut ctx,
                    &mut fn_ctx,
                    tag,
                    vfn,
                    &internal_ids,
                    &needed_helpers,
                    &mut helper_ids,
                    &mut const_texts,
                    &mut const_bytes,
                    &mut clone_shapes,
                    &mut host_calls,
                )?
            {
                compiled_variants.push(PendingVariant {
                    tag,
                    tramp_id,
                    param_words,
                    max_ckpt_words,
                    param_shapes: vfn.signature.parameters.clone(),
                    frame_bytes: logical_frame_bytes(vfn),
                    callees,
                    stack_bytes,
                });
            }
        }

        if compiled_variants.is_empty() {
            return Ok(None);
        }

        module
            .finalize_definitions()
            .map_err(|e| format!("finalize stackless proc module: {e}"))?;

        for pv in &compiled_variants {
            let vname = inlined_variants[pv.tag].as_ref().unwrap().name.as_str();
            frame_sizes.insert(vname, pv.stack_bytes);
            helper_edges.insert(vname, pv.callees.clone());
        }
        let mut stack_plans = stack::StackPlan::for_entries(&helper_edges, &frame_sizes);

        let all_fns_iter = needed_helpers
            .values()
            .copied()
            .chain(inlined_variants.iter().filter_map(Option::as_ref));
        let scratch = slots::ScratchLayout::for_functions(all_fns_iter)?;
        let clone_plans: Vec<ClonePlan> = clone_shapes
            .iter()
            .map(ClonePlan::new)
            .collect::<Option<_>>()
            .ok_or_else(|| "unsupported stackless clone layout".to_owned())?;

        let mut out_variants: Vec<Option<StacklessProcEntry>> = vec![None; variants.len()];
        for pv in compiled_variants {
            let vname = inlined_variants[pv.tag].as_ref().unwrap().name.as_str();
            let sp = stack_plans.remove(vname).expect("stack plan for stackless variant");
            let acyclic_stack_ok = sp.has_small_acyclic_bound();
            let code_ptr = module.get_finalized_function(pv.tramp_id);
            let trampoline: StacklessTrampoline = unsafe { std::mem::transmute(code_ptr) };
            out_variants[pv.tag] = Some(StacklessProcEntry {
                trampoline,
                param_words: pv.param_words,
                max_ckpt_words: pv.max_ckpt_words,
                param_shapes: pv.param_shapes,
                frame_bytes: pv.frame_bytes,
                acyclic_stack_ok,
                native_stack: Arc::new(sp),
            });
        }

        Ok(Some(Self {
            _module: memory,
            scratch,
            const_texts,
            const_bytes,
            _dispatch_tables: dispatch_tables,
            clone_plans,
            host_heap_ops,
            host_calls,
            closure_total_words,
            variants: out_variants,
        }))
    }
}

fn extract_spawn_variant_targets(
    seg_fn: &Function,
    variants: &[(String, Option<ValueShape>)],
    helpers_by_name: &HashMap<&str, &Function>,
) -> Vec<Option<String>> {
    let mut out = vec![None; variants.len()];
    if seg_fn.blocks.is_empty() {
        return out;
    }
    let p0 = seg_fn.parameters[0];
    let mut p0_aliases: HashSet<Reg> = HashSet::from([p0]);
    let mut invoke_name_opt: Option<&str> = None;
    for op in &seg_fn.blocks[0].operations {
        match op {
            Op::Clone { dest, source } if p0_aliases.contains(source) => {
                p0_aliases.insert(*dest);
            }
            Op::CallUnit { name, args } | Op::Call { name, args, .. }
                if args.len() == 1
                    && p0_aliases.contains(&args[0])
                    && helpers_by_name.contains_key(name.as_str()) =>
            {
                invoke_name_opt = Some(name.as_str());
                break;
            }
            _ => {}
        }
    }
    let (invoke_name, invoke_fn) = match invoke_name_opt.and_then(|n| helpers_by_name.get(n).map(|&f| (n, f))) {
        Some(pair) if pair.1.parameters.len() == 1 => pair,
        _ => (seg_fn.name.as_str(), seg_fn),
    };
    let inv_p0 = invoke_fn.parameters[0];
    let mut inv_aliases: HashSet<Reg> = HashSet::from([inv_p0]);
    for blk in &invoke_fn.blocks {
        for op in &blk.operations {
            if let Op::Clone { dest, source } = op {
                if inv_aliases.contains(source) {
                    inv_aliases.insert(*dest);
                }
            }
        }
    }

    for blk in &invoke_fn.blocks {
        let Some(Exit::Branch { condition, yes, .. }) = &blk.exit else {
            continue;
        };
        let Some(tag) = blk.operations.iter().find_map(|op| match op {
            Op::Test {
                dest,
                source,
                variant: SumVariant::Named(t),
            } if *dest == *condition && inv_aliases.contains(source) => Some(*t as usize),
            _ => None,
        }) else {
            continue;
        };
        if tag >= variants.len() || yes.0 >= invoke_fn.blocks.len() {
            continue;
        }
        let arm_blk = &invoke_fn.blocks[yes.0];
        let arm_ret_ok = match &arm_blk.exit {
            Some(Exit::ReturnUnit | Exit::Return(_)) => true,
            Some(Exit::Jump(j)) if j.0 < invoke_fn.blocks.len() => {
                let jblk = &invoke_fn.blocks[j.0];
                jblk.operations.is_empty()
                    && matches!(jblk.exit, Some(Exit::ReturnUnit | Exit::Return(_)))
            }
            _ => false,
        };
        if !arm_ret_ok {
            continue;
        }
        // Trace local definitions inside `arm_blk` to verify exact field forwarding `0..K`.
        let mut extracted_env: Option<Reg> = None;
        let mut field_of_reg: HashMap<Reg, usize> = HashMap::new();
        let mut call_found: Option<(&str, &[Reg])> = None;
        let mut arm_clean = true;

        for op in &arm_blk.operations {
            match op {
                Op::Extract {
                    dest,
                    source,
                    variant: SumVariant::Named(t),
                } if inv_aliases.contains(source) && (*t as usize) == tag => {
                    extracted_env = Some(*dest);
                }
                Op::Field {
                    dest,
                    source,
                    index,
                } if Some(*source) == extracted_env => {
                    field_of_reg.insert(*dest, *index);
                }
                Op::Clone { dest, source } => {
                    if let Some(&fidx) = field_of_reg.get(source) {
                        field_of_reg.insert(*dest, fidx);
                    } else {
                        arm_clean = false;
                        break;
                    }
                }
                Op::CallUnit { name, args } | Op::Call { name, args, .. } => {
                    if name == "assert" || name == invoke_name || call_found.is_some() {
                        arm_clean = false;
                        break;
                    }
                    call_found = Some((name.as_str(), args.as_slice()));
                }
                Op::Const { .. } => {}
                _ => {
                    arm_clean = false;
                    break;
                }
            }
        }
        if !arm_clean {
            continue;
        }
        let Some((target_name, call_args)) = call_found else {
            continue;
        };
        let Some(&target_fn) = helpers_by_name.get(target_name) else {
            continue;
        };
        if target_fn.recoverable
            || !target_fn.captures.is_empty()
            || target_fn.parameters.len() != call_args.len()
            || !target_fn
                .signature
                .parameters
                .iter()
                .all(is_self_contained_flat_shape)
        {
            continue;
        }
        match &variants[tag].1 {
            None => {
                if !call_args.is_empty() {
                    continue;
                }
            }
            Some(ValueShape::Struct { fields, .. }) => {
                if fields.len() != call_args.len() {
                    continue;
                }
                let order_ok = call_args
                    .iter()
                    .enumerate()
                    .all(|(i, r)| field_of_reg.get(r) == Some(&i))
                    && fields
                        .iter()
                        .zip(&target_fn.signature.parameters)
                        .all(|((_, fs), ps)| fs == ps);
                if !order_ok {
                    continue;
                }
            }
            Some(_) => continue,
        }
        out[tag] = Some(target_name.to_owned());
    }
    out
}

fn collect_stackless_callees(func: &Function) -> Option<Vec<String>> {
    if func.recoverable || !func.captures.is_empty() {
        return None;
    }
    for s in &func.kinds {
        ShapeLayout::of(s)?;
    }
    let mut callees = Vec::new();
    for blk in &func.blocks {
        if matches!(blk.exit, Some(Exit::ReturnCaptured { .. })) {
            return None;
        }
        for op in &blk.operations {
            if let Op::Call { name, .. } | Op::CallUnit { name, .. } = op {
                if name == celc_mir::nested::STACKTRACE
                    || name == celc_mir::nested::CODE_APPLY
                    || classify_heap_intrinsic(name).is_some()
                    || super::codecs::operation(name).is_some()
                {
                    return None;
                }
                if print_builtin_kind(name).is_some() || host_call::recognizes(name) {
                    continue;
                }
                if !callees.iter().any(|c| c == name) {
                    callees.push(name.clone());
                }
            }
        }
    }
    Some(callees)
}

fn has_suspending_cycle<'a>(
    start: &'a str,
    helpers: &HashMap<&'a str, &'a Function>,
    reaches_suspend: &HashSet<&'a str>,
    state: &mut HashMap<&'a str, u8>,
) -> bool {
    match state.get(start).copied() {
        Some(1) => return true,
        Some(2) => return false,
        _ => {}
    }
    state.insert(start, 1);
    if let Some(&f) = helpers.get(start) {
        for blk in &f.blocks {
            for op in &blk.operations {
                if let Op::Call { name, .. } | Op::CallUnit { name, .. } = op {
                    if reaches_suspend.contains(name.as_str())
                        && has_suspending_cycle(name.as_str(), helpers, reaches_suspend, state)
                    {
                        return true;
                    }
                }
            }
        }
    }
    state.insert(start, 2);
    false
}

fn build_inlined_stackless_mir<'a>(
    tag: usize,
    target_fn: &'a Function,
    helpers_by_name: &HashMap<&'a str, &'a Function>,
    reaches_suspend: &HashSet<&'a str>,
) -> Option<Function> {
    let mut cycle_state = HashMap::new();
    if has_suspending_cycle(
        target_fn.name.as_str(),
        helpers_by_name,
        reaches_suspend,
        &mut cycle_state,
    ) {
        return None;
    }

    let mut work = target_fn.clone();
    work.name = format!("__cel_ps_variant_{tag}");
    work.signature.result = None;
    for blk in &mut work.blocks {
        if matches!(blk.exit, Some(Exit::Return(_))) {
            blk.exit = Some(Exit::ReturnUnit);
        }
    }

    // 1. If `work` is a single-block thin spawn wrapper (e.g. `__cel_lambda_*` or
    //    `__cel_proc_void_entry_*`) forwarding directly to a single non-self-recursive
    //    helper function (including CPU-only `while` loops), inline that direct body first.
    if work.blocks.len() == 1 {
        let call_indices: Vec<usize> = work.blocks[0]
            .operations
            .iter()
            .enumerate()
            .filter_map(|(oi, op)| match op {
                Op::Call { name, .. } | Op::CallUnit { name, .. }
                    if helpers_by_name.contains_key(name.as_str()) =>
                {
                    Some(oi)
                }
                _ => None,
            })
            .collect();
        if call_indices.len() == 1 {
            let oi = call_indices[0];
            let cname = match &work.blocks[0].operations[oi] {
                Op::Call { name, .. } | Op::CallUnit { name, .. } => name.clone(),
                _ => unreachable!(),
            };
            if let Some(&callee) = helpers_by_name.get(cname.as_str()) {
                let self_rec = callee.blocks.iter().flat_map(|b| &b.operations).any(|op| {
                    matches!(op, Op::Call { name, .. } | Op::CallUnit { name, .. } if name == &callee.name)
                });
                if !self_rec && callee.blocks.len() <= 192 {
                    inline_call_at(&mut work, 0, oi, callee)?;
                }
            }
        }
    }

    // 2. Iteratively inline every remaining call to any `reaches_suspend` helper so
    //    100% of suspending operations reside at depth 0 of `work`.
    const MAX_INLINE_STEPS: usize = 24;
    const MAX_TOTAL_BLOCKS: usize = 256;
    let mut steps = 0usize;
    loop {
        let mut next_site: Option<(usize, usize, String)> = None;
        'outer: for (bi, blk) in work.blocks.iter().enumerate() {
            for (oi, op) in blk.operations.iter().enumerate() {
                if let Op::Call { name, .. } | Op::CallUnit { name, .. } = op {
                    if reaches_suspend.contains(name.as_str()) {
                        next_site = Some((bi, oi, name.clone()));
                        break 'outer;
                    }
                }
            }
        }
        let Some((bi, oi, cname)) = next_site else {
            break;
        };
        if steps >= MAX_INLINE_STEPS {
            return None;
        }
        let &callee = helpers_by_name.get(cname.as_str())?;
        if work.blocks.len() + callee.blocks.len() > MAX_TOTAL_BLOCKS {
            return None;
        }
        inline_call_at(&mut work, bi, oi, callee)?;
        steps += 1;
    }

    // Require at least one suspending op OR one back-edge loop; pure one-shot acyclic
    // spawns already have `spawn_oneshot_jit` and don't even park.
    let has_suspend_or_loop = work.blocks.iter().enumerate().any(|(bi, blk)| {
        let has_susp = blk.operations.iter().any(|op| match op {
            Op::Call { name, .. } | Op::CallUnit { name, .. } => is_suspending_call_name(name),
            _ => false,
        });
        let has_back = match &blk.exit {
            Some(Exit::Jump(t)) => t.0 <= bi,
            Some(Exit::Branch { yes, no, .. }) => yes.0 <= bi || no.0 <= bi,
            _ => false,
        };
        has_susp || has_back
    });
    if !has_suspend_or_loop {
        return None;
    }
    Some(work)
}

fn remap_op_regs_and_blocks(op: &Op, reg_off: usize, blk_off: usize) -> Op {
    let r = |reg: Reg| Reg(reg.0 + reg_off);
    match op {
        Op::Const { dest, value } => Op::Const {
            dest: r(*dest),
            value: value.clone(),
        },
        Op::Array { dest, elements } => Op::Array {
            dest: r(*dest),
            elements: elements.iter().map(|x| r(*x)).collect(),
        },
        Op::Index {
            dest,
            source,
            index,
        } => Op::Index {
            dest: r(*dest),
            source: r(*source),
            index: r(*index),
        },
        Op::WithIndex {
            dest,
            source,
            index,
            value,
        } => Op::WithIndex {
            dest: r(*dest),
            source: r(*source),
            index: r(*index),
            value: r(*value),
        },
        Op::Slice {
            dest,
            source,
            start,
            end,
        } => Op::Slice {
            dest: r(*dest),
            source: r(*source),
            start: r(*start),
            end: r(*end),
        },
        Op::Len { dest, source } => Op::Len {
            dest: r(*dest),
            source: r(*source),
        },
        Op::TextConcat { dest, left, right } => Op::TextConcat {
            dest: r(*dest),
            left: r(*left),
            right: r(*right),
        },
        Op::TextClone { dest, source } => Op::TextClone {
            dest: r(*dest),
            source: r(*source),
        },
        Op::TextSplice {
            dest,
            source,
            start,
            end,
            replacement,
        } => Op::TextSplice {
            dest: r(*dest),
            source: r(*source),
            start: r(*start),
            end: r(*end),
            replacement: r(*replacement),
        },
        Op::TextTruncate {
            dest,
            source,
            length,
        } => Op::TextTruncate {
            dest: r(*dest),
            source: r(*source),
            length: r(*length),
        },
        Op::TextQuery {
            dest,
            source,
            needle,
            query,
        } => Op::TextQuery {
            dest: r(*dest),
            source: r(*source),
            needle: r(*needle),
            query: *query,
        },
        Op::Clone { dest, source } => Op::Clone {
            dest: r(*dest),
            source: r(*source),
        },
        Op::MapNew { dest } => Op::MapNew { dest: r(*dest) },
        Op::MapPut {
            dest,
            source,
            key,
            value,
        } => Op::MapPut {
            dest: r(*dest),
            source: r(*source),
            key: r(*key),
            value: r(*value),
        },
        Op::MapGet { dest, source, key } => Op::MapGet {
            dest: r(*dest),
            source: r(*source),
            key: r(*key),
        },
        Op::MapRemove {
            dest,
            updated,
            source,
            key,
        } => Op::MapRemove {
            dest: r(*dest),
            updated: r(*updated),
            source: r(*source),
            key: r(*key),
        },
        Op::BinaryNew { dest } => Op::BinaryNew { dest: r(*dest) },
        Op::BinaryPush {
            dest,
            source,
            value,
        } => Op::BinaryPush {
            dest: r(*dest),
            source: r(*source),
            value: r(*value),
        },
        Op::BinaryConcat { dest, left, right } => Op::BinaryConcat {
            dest: r(*dest),
            left: r(*left),
            right: r(*right),
        },
        Op::VecNew { dest, capacity } => Op::VecNew {
            dest: r(*dest),
            capacity: r(*capacity),
        },
        Op::VecFrom { dest, source } => Op::VecFrom {
            dest: r(*dest),
            source: r(*source),
        },
        Op::VecPush {
            dest,
            source,
            value,
        } => Op::VecPush {
            dest: r(*dest),
            source: r(*source),
            value: r(*value),
        },
        Op::VecInsert {
            dest,
            source,
            index,
            value,
        } => Op::VecInsert {
            dest: r(*dest),
            source: r(*source),
            index: r(*index),
            value: r(*value),
        },
        Op::VecReserve {
            dest,
            source,
            additional,
        } => Op::VecReserve {
            dest: r(*dest),
            source: r(*source),
            additional: r(*additional),
        },
        Op::VecClear { dest, source } => Op::VecClear {
            dest: r(*dest),
            source: r(*source),
        },
        Op::VecClone { dest, source } => Op::VecClone {
            dest: r(*dest),
            source: r(*source),
        },
        Op::VecExtend {
            dest,
            source,
            other,
        } => Op::VecExtend {
            dest: r(*dest),
            source: r(*source),
            other: r(*other),
        },
        Op::VecTruncate {
            dest,
            source,
            length,
        } => Op::VecTruncate {
            dest: r(*dest),
            source: r(*source),
            length: r(*length),
        },
        Op::VecReverse { dest, source } => Op::VecReverse {
            dest: r(*dest),
            source: r(*source),
        },
        Op::VecSwap {
            dest,
            source,
            left,
            right,
        } => Op::VecSwap {
            dest: r(*dest),
            source: r(*source),
            left: r(*left),
            right: r(*right),
        },
        Op::VecPop {
            dest,
            updated,
            source,
        } => Op::VecPop {
            dest: r(*dest),
            updated: r(*updated),
            source: r(*source),
        },
        Op::VecRemove {
            dest,
            updated,
            source,
            index,
        } => Op::VecRemove {
            dest: r(*dest),
            updated: r(*updated),
            source: r(*source),
            index: r(*index),
        },
        Op::Capacity { dest, source } => Op::Capacity {
            dest: r(*dest),
            source: r(*source),
        },
        Op::Record { dest, fields } => Op::Record {
            dest: r(*dest),
            fields: fields.iter().map(|x| r(*x)).collect(),
        },
        Op::Field {
            dest,
            source,
            index,
        } => Op::Field {
            dest: r(*dest),
            source: r(*source),
            index: *index,
        },
        Op::WithField {
            dest,
            source,
            index,
            value,
        } => Op::WithField {
            dest: r(*dest),
            source: r(*source),
            index: *index,
            value: r(*value),
        },
        Op::Make {
            dest,
            variant,
            payload,
        } => Op::Make {
            dest: r(*dest),
            variant: *variant,
            payload: payload.map(r),
        },
        Op::Test {
            dest,
            source,
            variant,
        } => Op::Test {
            dest: r(*dest),
            source: r(*source),
            variant: *variant,
        },
        Op::Extract {
            dest,
            source,
            variant,
        } => Op::Extract {
            dest: r(*dest),
            source: r(*source),
            variant: *variant,
        },
        Op::Equal { dest, left, right } => Op::Equal {
            dest: r(*dest),
            left: r(*left),
            right: r(*right),
        },
        Op::Binary {
            dest,
            op,
            left,
            right,
        } => Op::Binary {
            dest: r(*dest),
            op: *op,
            left: r(*left),
            right: r(*right),
        },
        Op::Unary { dest, op, value } => Op::Unary {
            dest: r(*dest),
            op: *op,
            value: r(*value),
        },
        Op::Call { dest, name, args } => Op::Call {
            dest: r(*dest),
            name: name.clone(),
            args: args.iter().map(|x| r(*x)).collect(),
        },
        Op::CallUnit { name, args } => Op::CallUnit {
            name: name.clone(),
            args: args.iter().map(|x| r(*x)).collect(),
        },
        Op::Phi { dest, sources } => Op::Phi {
            dest: r(*dest),
            sources: sources
                .iter()
                .map(|(b, s)| (MirBlock(b.0 + blk_off), r(*s)))
                .collect(),
        },
    }
}

fn inline_call_at(
    caller: &mut Function,
    b_idx: usize,
    op_idx: usize,
    callee: &Function,
) -> Option<()> {
    if callee.recoverable
        || !callee.captures.is_empty()
        || callee.blocks.is_empty()
        || callee.blocks[0]
            .operations
            .iter()
            .any(|op| matches!(op, Op::Phi { .. }))
    {
        return None;
    }
    let (call_dest, call_args) = match &caller.blocks[b_idx].operations[op_idx] {
        Op::Call { dest, args, .. } => (Some(*dest), args.clone()),
        Op::CallUnit { args, .. } => (None, args.clone()),
        _ => return None,
    };
    if call_args.len() != callee.parameters.len() {
        return None;
    }

    let reg_off = caller.kinds.len();
    caller.kinds.extend(callee.kinds.iter().cloned());
    for (sym, tbl) in &callee.const_tables {
        if !caller.const_tables.iter().any(|(s, _)| s == sym) {
            caller.const_tables.push((sym.clone(), Arc::clone(tbl)));
        }
    }

    while caller.locations.len() < caller.blocks.len() {
        caller.locations.push(Vec::new());
    }
    let mut post_ops = caller.blocks[b_idx].operations.split_off(op_idx + 1);
    let _removed_call = caller.blocks[b_idx].operations.pop();
    let post_locs = if caller.locations[b_idx].len() > op_idx + 1 {
        let tail = caller.locations[b_idx].split_off(op_idx + 1);
        let _ = caller.locations[b_idx].pop();
        tail
    } else {
        caller.locations[b_idx].truncate(op_idx);
        vec![None; post_ops.len()]
    };
    let orig_exit = caller.blocks[b_idx].exit.take();

    let after_blk_idx = caller.blocks.len();
    // Redirect any existing Phi predecessor referencing `b_idx` to `after_blk_idx`
    // because `b_idx`'s outgoing edges (`orig_exit`) now leave from `after_blk_idx`!
    for existing in &mut caller.blocks {
        for op in &mut existing.operations {
            if let Op::Phi { sources, .. } = op {
                for (pred, _) in sources {
                    if pred.0 == b_idx {
                        *pred = MirBlock(after_blk_idx);
                    }
                }
            }
        }
    }

    // Bind callee parameters in `caller.blocks[b_idx]` via `Op::Clone`.
    for (&c_param, &arg_reg) in callee.parameters.iter().zip(call_args.iter()) {
        caller.blocks[b_idx].operations.push(Op::Clone {
            dest: Reg(reg_off + c_param.0),
            source: arg_reg,
        });
        caller.locations[b_idx].push(None);
    }

    // Reserve `after_blk_idx` before appending remapped callee blocks.
    caller.blocks.push(BasicBlock {
        operations: Vec::new(),
        exit: orig_exit,
    });
    caller.locations.push(Vec::new());

    let callee_blk_off = caller.blocks.len();
    caller.blocks[b_idx].exit = Some(Exit::Jump(MirBlock(callee_blk_off)));

    let mut return_sources: Vec<(MirBlock, Reg)> = Vec::new();
    for (ci, cblk) in callee.blocks.iter().enumerate() {
        let mapped_idx = callee_blk_off + ci;
        let mapped_ops: Vec<Op> = cblk
            .operations
            .iter()
            .map(|op| remap_op_regs_and_blocks(op, reg_off, callee_blk_off))
            .collect();
        let mapped_locs = callee
            .locations
            .get(ci)
            .cloned()
            .unwrap_or_else(|| vec![None; mapped_ops.len()]);
        let mapped_exit = match &cblk.exit {
            Some(Exit::Jump(t)) => Some(Exit::Jump(MirBlock(t.0 + callee_blk_off))),
            Some(Exit::Branch {
                condition,
                yes,
                no,
            }) => Some(Exit::Branch {
                condition: Reg(condition.0 + reg_off),
                yes: MirBlock(yes.0 + callee_blk_off),
                no: MirBlock(no.0 + callee_blk_off),
            }),
            Some(Exit::Return(ret_r)) => {
                return_sources.push((MirBlock(mapped_idx), Reg(ret_r.0 + reg_off)));
                Some(Exit::Jump(MirBlock(after_blk_idx)))
            }
            Some(Exit::ReturnUnit) => Some(Exit::Jump(MirBlock(after_blk_idx))),
            Some(Exit::Trap) => Some(Exit::Trap),
            Some(Exit::ReturnCaptured { .. }) => return None,
            None => None,
        };
        caller.blocks.push(BasicBlock {
            operations: mapped_ops,
            exit: mapped_exit,
        });
        caller.locations.push(mapped_locs);
    }

    let mut final_after_ops = Vec::with_capacity(post_ops.len() + 1);
    let mut final_after_locs = Vec::with_capacity(post_locs.len() + 1);
    if return_sources.is_empty() {
        post_ops.clear();
        caller.blocks[after_blk_idx].exit = Some(Exit::Trap);
    } else if let Some(dest) = call_dest {
        if return_sources.len() == 1 {
            final_after_ops.push(Op::Clone {
                dest,
                source: return_sources[0].1,
            });
            final_after_locs.push(None);
        } else {
            final_after_ops.push(Op::Phi {
                dest,
                sources: return_sources,
            });
            final_after_locs.push(None);
        }
    }
    final_after_ops.append(&mut post_ops);
    final_after_locs.extend(post_locs.into_iter().take(final_after_ops.len()));
    caller.blocks[after_blk_idx].operations = final_after_ops;
    caller.locations[after_blk_idx] = final_after_locs;
    Some(())
}

struct PureScalarConst {
    words: [u64; 2],
    len: u8,
}

fn try_encode_pure_const(shape: &ValueShape, val: &Value) -> Option<PureScalarConst> {
    match (shape, val) {
        (ValueShape::I64, Value::I64(v)) => Some(PureScalarConst {
            words: [*v as u64, 0],
            len: 1,
        }),
        (ValueShape::U64, Value::U64(v)) => Some(PureScalarConst {
            words: [*v, 0],
            len: 1,
        }),
        (ValueShape::Narrow(k), Value::I64(v)) if k.signed() && k.contains(i128::from(*v)) => {
            Some(PureScalarConst {
                words: [*v as u64, 0],
                len: 1,
            })
        }
        (ValueShape::Narrow(k), Value::U64(v)) if !k.signed() && k.contains(i128::from(*v)) => {
            Some(PureScalarConst {
                words: [*v, 0],
                len: 1,
            })
        }
        (ValueShape::Bool, Value::Bool(b)) => Some(PureScalarConst {
            words: [u64::from(*b), 0],
            len: 1,
        }),
        (ValueShape::Char, Value::Char(c)) => Some(PureScalarConst {
            words: [u64::from(*c as u32), 0],
            len: 1,
        }),
        (ValueShape::Atom, Value::Atom(a)) => Some(PureScalarConst {
            words: [a.raw(), 0],
            len: 1,
        }),
        (ValueShape::Float(FloatKind::F32), Value::Float(FloatValue::F32(bits))) => {
            Some(PureScalarConst {
                words: [u64::from(*bits), 0],
                len: 1,
            })
        }
        (ValueShape::Float(FloatKind::F64), Value::Float(FloatValue::F64(bits))) => {
            Some(PureScalarConst {
                words: [*bits, 0],
                len: 1,
            })
        }
        (ValueShape::Wide(WideInt::I128), Value::Wide(WideValue::I128(v))) => {
            let bits = *v as u128;
            Some(PureScalarConst {
                words: [bits as u64, (bits >> 64) as u64],
                len: 2,
            })
        }
        (ValueShape::Wide(WideInt::U128), Value::Wide(WideValue::U128(v))) => {
            Some(PureScalarConst {
                words: [*v as u64, (*v >> 64) as u64],
                len: 2,
            })
        }
        _ => None,
    }
}

struct LivenessResult {
    live_after_phis: Vec<Vec<Reg>>,
    live_after_op: Vec<Vec<Vec<Reg>>>,
}

fn compute_exact_liveness(func: &Function) -> LivenessResult {
    let nb = func.blocks.len();
    let nr = func.kinds.len();
    let mut phi_defs: Vec<Vec<bool>> = vec![vec![false; nr]; nb];
    let mut succs: Vec<Vec<usize>> = vec![Vec::new(); nb];

    for (bi, blk) in func.blocks.iter().enumerate() {
        for op in &blk.operations {
            if let Op::Phi { dest, .. } = op {
                phi_defs[bi][dest.0] = true;
            }
        }
        match &blk.exit {
            Some(Exit::Jump(t)) => succs[bi].push(t.0),
            Some(Exit::Branch { yes, no, .. }) => {
                succs[bi].push(yes.0);
                if no.0 != yes.0 {
                    succs[bi].push(no.0);
                }
            }
            _ => {}
        }
    }

    let mut live_after_phis_bits: Vec<Vec<bool>> = vec![vec![false; nr]; nb];
    let mut changed = true;
    while changed {
        changed = false;
        for bi in (0..nb).rev() {
            let blk = &func.blocks[bi];
            let mut live = vec![false; nr];
            for &si in &succs[bi] {
                for r in 0..nr {
                    if live_after_phis_bits[si][r] && !phi_defs[si][r] {
                        live[r] = true;
                    }
                }
                for op in &func.blocks[si].operations {
                    if let Op::Phi { dest, sources } = op {
                        if live_after_phis_bits[si][dest.0] {
                            for &(pred, src) in sources {
                                if pred.0 == bi {
                                    live[src.0] = true;
                                }
                            }
                        }
                    }
                }
            }
            match &blk.exit {
                Some(Exit::Return(r) | Exit::Branch { condition: r, .. }) => {
                    live[r.0] = true;
                }
                Some(Exit::ReturnCaptured { reply, values }) => {
                    for r in reply.iter().chain(values) {
                        live[r.0] = true;
                    }
                }
                _ => {}
            }
            for op in blk.operations.iter().rev() {
                if matches!(op, Op::Phi { .. }) {
                    continue;
                }
                for d in celc_mir::nested::defined_register_iter(op) {
                    live[d.0] = false;
                }
                for u in celc_mir::nested::operand_iter(op) {
                    live[u.0] = true;
                }
            }
            for r in 0..nr {
                if live[r] && !live_after_phis_bits[bi][r] {
                    live_after_phis_bits[bi][r] = true;
                    changed = true;
                }
            }
        }
    }

    let to_reg_vec = |bits: &[bool]| -> Vec<Reg> {
        bits.iter()
            .enumerate()
            .filter_map(|(i, &b)| b.then_some(Reg(i)))
            .collect()
    };

    let mut live_after_phis = Vec::with_capacity(nb);
    let mut live_after_op = Vec::with_capacity(nb);
    for (bi, blk) in func.blocks.iter().enumerate() {
        live_after_phis.push(to_reg_vec(&live_after_phis_bits[bi]));
        let mut live = vec![false; nr];
        for &si in &succs[bi] {
            for r in 0..nr {
                if live_after_phis_bits[si][r] && !phi_defs[si][r] {
                    live[r] = true;
                }
            }
            for op in &func.blocks[si].operations {
                if let Op::Phi { dest, sources } = op {
                    if live_after_phis_bits[si][dest.0] {
                        for &(pred, src) in sources {
                            if pred.0 == bi {
                                live[src.0] = true;
                            }
                        }
                    }
                }
            }
        }
        match &blk.exit {
            Some(Exit::Return(r) | Exit::Branch { condition: r, .. }) => {
                live[r.0] = true;
            }
            Some(Exit::ReturnCaptured { reply, values }) => {
                for r in reply.iter().chain(values) {
                    live[r.0] = true;
                }
            }
            _ => {}
        }
        let mut per_op: Vec<Vec<Reg>> = vec![Vec::new(); blk.operations.len()];
        for (oi, op) in blk.operations.iter().enumerate().rev() {
            per_op[oi] = to_reg_vec(&live);
            if matches!(op, Op::Phi { .. }) {
                continue;
            }
            for d in celc_mir::nested::defined_register_iter(op) {
                live[d.0] = false;
            }
            for u in celc_mir::nested::operand_iter(op) {
                live[u.0] = true;
            }
        }
        live_after_op.push(per_op);
    }

    LivenessResult {
        live_after_phis,
        live_after_op,
    }
}

struct CheckpointSite {
    site_id: u32,
    ckpt_regs: Vec<Reg>,
    const_regs: Vec<Reg>,
    ckpt_words: usize,
}

fn zero_clif_val(builder: &mut FunctionBuilder, ty: types::Type) -> ClifVal {
    match ty {
        types::I8 | types::I16 | types::I32 | types::I64 => builder.ins().iconst(ty, 0),
        types::F32 => builder.ins().f32const(0.0),
        types::F64 => builder.ins().f64const(0.0),
        _ => unreachable!("unsupported Cranelift slot type {ty:?}"),
    }
}

fn emit_rematerialized_const(
    builder: &mut FunctionBuilder,
    c: &PureScalarConst,
    slot_tys: &[types::Type],
    vars: &[Variable],
) {
    for (i, (&ty, &var)) in slot_tys.iter().zip(vars.iter()).enumerate() {
        let bits = c.words[i];
        let val = match ty {
            types::I64 => builder.ins().iconst(types::I64, bits as i64),
            types::I32 => builder.ins().iconst(types::I32, (bits as u32) as i64),
            types::I8 => builder.ins().iconst(types::I8, (bits as u8) as i64),
            types::F32 => builder.ins().f32const(f32::from_bits(bits as u32)),
            types::F64 => builder.ins().f64const(f64::from_bits(bits)),
            _ => unreachable!(),
        };
        builder.def_var(var, val);
    }
}

#[allow(clippy::too_many_arguments)]
fn compile_stackless_variant_fn(
    module: &mut JITModule,
    ctx: &mut Context,
    fn_ctx: &mut FunctionBuilderContext,
    tag: usize,
    func: &Function,
    internal_ids: &HashMap<String, FuncId>,
    helper_fns: &HashMap<&str, &Function>,
    helper_ids: &mut RuntimeHelperIds,
    const_texts: &mut Vec<String>,
    const_bytes: &mut Vec<Arc<[u8]>>,
    clone_shapes: &mut Vec<ValueShape>,
    host_calls: &mut host_call::Calls,
) -> Result<Option<(FuncId, usize, usize, usize)>, String> {
    let nr = func.kinds.len();
    let mut layouts: Vec<Vec<types::Type>> = Vec::with_capacity(nr);
    for shape in &func.kinds {
        let Some(l) = ShapeLayout::of(shape) else {
            return Ok(None);
        };
        layouts.push(l.slots);
    }

    let mut param_words = 0usize;
    for pshape in &func.signature.parameters {
        if !is_self_contained_flat_shape(pshape) {
            return Ok(None);
        }
        param_words += slot_count(pshape).unwrap_or(0);
    }

    // Identify registers defined solely once by `Op::Const` with a pure scalar literal.
    let mut def_counts = vec![0u32; nr];
    for &p in &func.parameters {
        def_counts[p.0] += 2;
    }
    for blk in &func.blocks {
        for op in &blk.operations {
            for d in celc_mir::nested::defined_register_iter(op) {
                def_counts[d.0] = def_counts[d.0].saturating_add(1);
            }
        }
    }
    let mut pure_consts: Vec<Option<PureScalarConst>> = (0..nr).map(|_| None).collect();
    let mut const_ints: Vec<Option<u64>> = vec![None; nr];
    for blk in &func.blocks {
        for op in &blk.operations {
            if let Op::Const { dest, value } = op {
                if def_counts[dest.0] == 1 {
                    if let Some(pc) = try_encode_pure_const(&func.kinds[dest.0], value) {
                        if pc.len as usize == layouts[dest.0].len() {
                            match value {
                                Value::U64(v) => const_ints[dest.0] = Some(*v),
                                Value::I64(v) => const_ints[dest.0] = Some(*v as u64),
                                Value::Bool(b) => const_ints[dest.0] = Some(u64::from(*b)),
                                _ => {}
                            }
                            pure_consts[dest.0] = Some(pc);
                        }
                    }
                }
            }
        }
    }

    let schedule = crate::jit_fuel::Schedule::new(func, crate::jit_fuel::ordinary(func));
    let liveness = compute_exact_liveness(func);

    let mut hdr_site_by_block: Vec<Option<usize>> = vec![None; func.blocks.len()];
    let mut op_site_map: HashMap<(usize, usize), usize> = HashMap::new();
    let mut sites: Vec<CheckpointSite> = Vec::new();
    let mut max_ckpt_words = 0usize;

    let build_site = |site_id: u32,
                      live_regs: &[Reg],
                      dest: Option<Reg>|
     -> Option<CheckpointSite> {
        if let Some(d) = dest {
            if !is_self_contained_flat_shape(&func.kinds[d.0]) {
                return None;
            }
        }
        let mut ckpt_regs = Vec::new();
        let mut const_regs = Vec::new();
        let mut ckpt_words = 0usize;
        for &r in live_regs {
            if Some(r) == dest {
                continue;
            }
            if pure_consts[r.0].is_some() {
                const_regs.push(r);
            } else {
                if !is_self_contained_flat_shape(&func.kinds[r.0]) {
                    return None;
                }
                ckpt_words += layouts[r.0].len();
                ckpt_regs.push(r);
            }
        }
        Some(CheckpointSite {
            site_id,
            ckpt_regs,
            const_regs,
            ckpt_words,
        })
    };

    for &b_idx in &schedule.order {
        if schedule.headers[b_idx] && schedule.costs[b_idx] > 0 {
            let sid = (sites.len() + 1) as u32;
            let Some(site) = build_site(sid, &liveness.live_after_phis[b_idx], None) else {
                return Ok(None);
            };
            max_ckpt_words = max_ckpt_words.max(site.ckpt_words);
            hdr_site_by_block[b_idx] = Some(sites.len());
            sites.push(site);
        }
        for (oi, op) in func.blocks[b_idx].operations.iter().enumerate() {
            match op {
                Op::Call { dest, name, .. } if is_suspending_call_name(name) => {
                    let sid = (sites.len() + 1) as u32;
                    let Some(site) =
                        build_site(sid, &liveness.live_after_op[b_idx][oi], Some(*dest))
                    else {
                        return Ok(None);
                    };
                    max_ckpt_words = max_ckpt_words.max(site.ckpt_words);
                    op_site_map.insert((b_idx, oi), sites.len());
                    sites.push(site);
                }
                Op::CallUnit { name, .. } if is_suspending_call_name(name) => {
                    let sid = (sites.len() + 1) as u32;
                    let Some(site) = build_site(sid, &liveness.live_after_op[b_idx][oi], None)
                    else {
                        return Ok(None);
                    };
                    max_ckpt_words = max_ckpt_words.max(site.ckpt_words);
                    op_site_map.insert((b_idx, oi), sites.len());
                    sites.push(site);
                }
                _ => {}
            }
        }
    }

    if sites.len() > u16::MAX as usize {
        return Ok(None);
    }

    let ptr_ty = module.target_config().pointer_type();
    let mut fast_sig = Signature::new(CallConv::Fast);
    fast_sig.params.push(AbiParam::new(ptr_ty));
    fast_sig.params.push(AbiParam::new(types::I64));
    fast_sig.returns.push(AbiParam::new(types::I8));
    let internal_id = module
        .declare_function(&format!("__cel_ps_fn_{tag}"), Linkage::Local, &fast_sig)
        .map_err(|e| format!("declare stackless fn {tag}: {e}"))?;

    let mut tramp_sig = module.make_signature();
    tramp_sig.params.push(AbiParam::new(ptr_ty));
    tramp_sig.params.push(AbiParam::new(types::I64));
    tramp_sig.returns.push(AbiParam::new(types::I32));
    let tramp_id = module
        .declare_function(&format!("__cel_ps_tramp_{tag}"), Linkage::Local, &tramp_sig)
        .map_err(|e| format!("declare stackless tramp {tag}: {e}"))?;

    // 1. Define C-ABI trampoline preserving Cranelift's pinned fuel register.
    {
        module.clear_context(ctx);
        ctx.func.signature = tramp_sig;
        let internal_ref = module.declare_func_in_func(internal_id, &mut ctx.func);
        let mut builder = FunctionBuilder::new(&mut ctx.func, fn_ctx);
        let entry = builder.create_block();
        builder.append_block_params_for_function_params(entry);
        builder.switch_to_block(entry);
        builder.seal_block(entry);

        let ctx_ptr = builder.block_params(entry)[0];
        let init_rem = builder.block_params(entry)[1];
        let saved = fuel_register::enter(&mut builder, ctx_ptr);
        let call = builder.ins().call(internal_ref, &[ctx_ptr, init_rem]);
        fuel_register::leave(&mut builder, ctx_ptr, saved);
        let status = builder.inst_results(call)[0];
        let status_i32 = builder.ins().uextend(types::I32, status);
        builder.ins().return_(&[status_i32]);
        builder.finalize();

        module
            .define_function(tramp_id, ctx)
            .map_err(|e| format!("define stackless tramp {tag}: {e}"))?;
        module.clear_context(ctx);
    }

    // 2. Define stackless checkpoint/resume internal function.
    module.clear_context(ctx);
    ctx.func.signature = fast_sig;
    let fuel = Counter::Local;
    let vector_plan = VectorPlan::build(func, None);
    let resets = celc_mir::vector_liveness::private_vec_resets(func).unwrap_or_default();
    let copies = vector_plan
        .as_ref()
        .map(|plan| super::phi::copy_edges(func, plan, &resets))
        .unwrap_or_default();

    let mut callee_refs: HashMap<String, FuncRef> = HashMap::new();
    let mut scalar_trees: HashSet<&str> = HashSet::new();
    for blk in &func.blocks {
        for op in &blk.operations {
            if let Op::Call { name, .. } | Op::CallUnit { name, .. } = op {
                if print_builtin_kind(name).is_some() || host_call::recognizes(name) {
                    continue;
                }
                if !callee_refs.contains_key(name) {
                    let cid = *internal_ids
                        .get(name)
                        .ok_or_else(|| format!("missing stackless helper {name}"))?;
                    callee_refs.insert(
                        name.clone(),
                        module.declare_func_in_func(cid, &mut ctx.func),
                    );
                    if helper_fns
                        .get(name.as_str())
                        .is_some_and(|f| scalar_self_recursion(f))
                    {
                        scalar_trees.insert(name.as_str());
                    }
                }
            }
        }
    }

    let mut helpers = RuntimeHelperRefs::new(module, helper_ids, &mut ctx.func, fuel);
    let mut builder = FunctionBuilder::new(&mut ctx.func, fn_ctx);

    let prologue = builder.create_block();
    builder.append_block_params_for_function_params(prologue);
    let fault_block = builder.create_block();
    builder.set_cold_block(fault_block);
    builder.append_block_param(fault_block, types::I8);

    // Declare Cranelift SSA `Variable`s for every MIR register slot (starting at 16; 0 is fuel).
    let mut next_var_id = 16u32;
    let mut reg_vars: Vec<Vec<Variable>> = Vec::with_capacity(nr);
    for slot_tys in &layouts {
        let mut vars = Vec::with_capacity(slot_tys.len());
        for &ty in slot_tys {
            let v = Variable::from_u32(next_var_id);
            next_var_id += 1;
            builder.declare_var(v, ty);
            vars.push(v);
        }
        reg_vars.push(vars);
    }

    type BlockPhis = Vec<(Reg, Vec<(MirBlock, Reg)>)>;
    let mut block_phis: Vec<BlockPhis> = Vec::with_capacity(func.blocks.len());
    let mut mir_blocks: Vec<Block> = Vec::with_capacity(func.blocks.len());
    for blk in &func.blocks {
        let mut phis = Vec::new();
        let cb = builder.create_block();
        for op in &blk.operations {
            if let Op::Phi { dest, sources } = op {
                phis.push((*dest, sources.clone()));
                for &ty in &layouts[dest.0] {
                    builder.append_block_param(cb, ty);
                }
            }
        }
        block_phis.push(phis);
        mir_blocks.push(cb);
    }

    let resume_blks: Vec<Block> = (0..sites.len()).map(|_| builder.create_block()).collect();

    // Emit prologue: initialize fuel, depth, default-zero vars, and branch on `proc_resume_site`.
    builder.switch_to_block(prologue);
    let ctx_ptr = builder.block_params(prologue)[0];
    let depth_rem = builder.block_params(prologue)[1];
    fuel.begin_frame(&mut builder, ctx_ptr);
    let next_rem = enter_frame(&mut builder, ctx_ptr, depth_rem, fault_block, false);
    reserve_frame(&mut builder, ctx_ptr, fault_block, func, false);

    for (r_idx, slot_tys) in layouts.iter().enumerate() {
        for (&ty, &var) in slot_tys.iter().zip(reg_vars[r_idx].iter()) {
            let z = zero_clif_val(&mut builder, ty);
            builder.def_var(var, z);
        }
    }

    let start_blk = builder.create_block();
    let resume_switch_blk = builder.create_block();
    let resume_site_val =
        builder
            .ins()
            .load(types::I32, MemFlags::trusted(), ctx_ptr, OFF_PROC_RESUME_SITE);
    let is_fresh = builder.ins().icmp_imm(IntCC::Equal, resume_site_val, 0);
    builder
        .ins()
        .brif(is_fresh, start_blk, &[], resume_switch_blk, &[]);

    // Fresh start (`proc_resume_site == 0`): load parameters from `ctx.arg_slots`.
    builder.switch_to_block(start_blk);
    let mut p_cursor = 0i32;
    for &preg in &func.parameters {
        for (&ty, &var) in layouts[preg.0].iter().zip(reg_vars[preg.0].iter()) {
            let raw = load_slot(&mut builder, ctx_ptr, OFF_ARG_SLOTS, p_cursor * 8);
            let unpacked = unpack_slot_from_i64(&mut builder, raw, ty);
            builder.def_var(var, unpacked);
            p_cursor += 1;
        }
    }
    builder.ins().jump(mir_blocks[0], &[]);

    // Resume dispatch (`proc_resume_site in 1..=S`).
    builder.switch_to_block(resume_switch_blk);
    let bad_resume_blk = builder.create_block();
    builder.set_cold_block(bad_resume_blk);
    if sites.is_empty() {
        builder.ins().jump(bad_resume_blk, &[]);
    } else {
        let mut sw = Switch::new();
        for (idx, site) in sites.iter().enumerate() {
            sw.set_entry(u128::from(site.site_id), resume_blks[idx]);
        }
        sw.emit(&mut builder, resume_site_val, bad_resume_blk);
    }
    builder.switch_to_block(bad_resume_blk);
    let inv_code = builder
        .ins()
        .iconst(types::I8, i64::from(FAULT_INVALID_VALUE));
    builder.ins().jump(fault_block, &[inv_code]);

    // Shared fault epilogue.
    builder.switch_to_block(fault_block);
    let fault_code = builder.block_params(fault_block)[0];
    fuel.write_abi(&mut builder, ctx_ptr);
    let fault_u32 = builder.ins().uextend(types::I32, fault_code);
    builder
        .ins()
        .store(MemFlags::trusted(), fault_u32, ctx_ptr, OFF_FAULT);
    builder.ins().return_(&[fault_code]);

    let mut regs_scratch: Vec<Vec<ClifVal>> = vec![Vec::new(); nr];

    for &b_idx in &schedule.order {
        let mir_block = &func.blocks[b_idx];
        builder.switch_to_block(mir_blocks[b_idx]);

        // Bind Phi block parameters into SSA `Variable`s.
        {
            let bparams: Vec<ClifVal> = builder.block_params(mir_blocks[b_idx]).to_vec();
            let mut p_off = 0usize;
            for (dest, _) in &block_phis[b_idx] {
                for &var in &reg_vars[dest.0] {
                    builder.def_var(var, bparams[p_off]);
                    p_off += 1;
                }
            }
        }

        // Loop-header cooperative safepoint (with stackless quantum checkpoint/resume).
        if let Some(s_idx) = hdr_site_by_block[b_idx] {
            let site = &sites[s_idx];
            let block_cost = schedule.costs[b_idx];
            let sp_import: MeteredImport = helpers.safepoint;
            let new_slice = sp_import.counter.subtract(&mut builder, block_cost);
            let need_sp = builder.ins().icmp_imm(IntCC::SignedLessThan, new_slice, 0);
            let sp_blk = builder.create_block();
            let check_yield_blk = builder.create_block();
            let yield_park_blk = builder.create_block();
            let hdr_body_blk = builder.create_block();
            builder.set_cold_block(sp_blk);
            builder.set_cold_block(check_yield_blk);
            builder.set_cold_block(yield_park_blk);

            builder
                .ins()
                .brif(need_sp, sp_blk, &[], hdr_body_blk, &[]);

            builder.switch_to_block(sp_blk);
            let sp_call = sp_import.call(&mut builder, &[ctx_ptr]);
            let sp_status = builder.inst_results(sp_call)[0];
            let sp_nonzero = builder.ins().icmp_imm(IntCC::NotEqual, sp_status, 0);
            builder
                .ins()
                .brif(sp_nonzero, check_yield_blk, &[], hdr_body_blk, &[]);

            builder.switch_to_block(check_yield_blk);
            let is_yield =
                builder
                    .ins()
                    .icmp_imm(IntCC::Equal, sp_status, i64::from(STATUS_PROC_YIELDED));
            builder
                .ins()
                .brif(is_yield, yield_park_blk, &[], fault_block, &[sp_status]);

            builder.switch_to_block(yield_park_blk);
            fuel.write_abi(&mut builder, ctx_ptr);
            let ckpt_ptr =
                builder
                    .ins()
                    .load(ptr_ty, MemFlags::trusted(), ctx_ptr, OFF_PROC_CKPT_PTR);
            let mut off = 0i32;
            for &r in &site.ckpt_regs {
                for (&var, &ty) in reg_vars[r.0].iter().zip(layouts[r.0].iter()) {
                    let v = builder.use_var(var);
                    let raw = pack_slot_to_i64(&mut builder, v, ty);
                    builder
                        .ins()
                        .store(MemFlags::trusted(), raw, ckpt_ptr, off * 8);
                    off += 1;
                }
            }
            let len_v = builder.ins().iconst(types::I32, i64::from(off));
            let sid_v = builder.ins().iconst(types::I32, i64::from(site.site_id));
            builder
                .ins()
                .store(MemFlags::trusted(), len_v, ctx_ptr, OFF_PROC_CKPT_LEN);
            builder
                .ins()
                .store(MemFlags::trusted(), sid_v, ctx_ptr, OFF_PROC_RESUME_SITE);
            let ret_y = builder
                .ins()
                .iconst(types::I8, i64::from(STATUS_PROC_YIELDED));
            builder.ins().return_(&[ret_y]);

            // Emit resume block for this loop-header safepoint yield site.
            builder.switch_to_block(resume_blks[s_idx]);
            for &cr in &site.const_regs {
                let pc = pure_consts[cr.0].as_ref().unwrap();
                emit_rematerialized_const(&mut builder, pc, &layouts[cr.0], &reg_vars[cr.0]);
            }
            let r_ckpt_ptr =
                builder
                    .ins()
                    .load(ptr_ty, MemFlags::trusted(), ctx_ptr, OFF_PROC_CKPT_PTR);
            let mut r_off = 0i32;
            for &r in &site.ckpt_regs {
                for (&var, &ty) in reg_vars[r.0].iter().zip(layouts[r.0].iter()) {
                    let raw =
                        builder
                            .ins()
                            .load(types::I64, MemFlags::trusted(), r_ckpt_ptr, r_off * 8);
                    let unpacked = unpack_slot_from_i64(&mut builder, raw, ty);
                    builder.def_var(var, unpacked);
                    r_off += 1;
                }
            }
            builder.ins().jump(hdr_body_blk, &[]);

            builder.switch_to_block(hdr_body_blk);
        } else if schedule.headers[b_idx] && schedule.costs[b_idx] > 0 {
            let sp = helpers.safepoint;
            charge_block(&mut builder, ctx_ptr, schedule.costs[b_idx], sp, fault_block);
        } else if b_idx == 0 && schedule.costs[0] > 0 {
            let sp = helpers.safepoint;
            charge_block(&mut builder, ctx_ptr, schedule.costs[0], sp, fault_block);
        }

        // Lower operations in `mir_block`.
        for (op_idx, op) in mir_block.operations.iter().enumerate() {
            if matches!(op, Op::Phi { .. }) {
                continue;
            }

            if let Some(&s_idx) = op_site_map.get(&(b_idx, op_idx)) {
                let site = &sites[s_idx];
                let (name, args, dest) = match op {
                    Op::Call { dest, name, args } => (name.as_str(), args.as_slice(), Some(*dest)),
                    Op::CallUnit { name, args } => (name.as_str(), args.as_slice(), None),
                    _ => unreachable!(),
                };
                let move_mask = vector_plan
                    .as_ref()
                    .map_or(0u64, |vp| vp.call_move_mask(b_idx, op_idx));
                let call_id =
                    host_call::intern(host_calls, name, func, args, dest, move_mask)?;
                let mut a_off = 0i32;
                for &arg in args {
                    for (&var, &ty) in reg_vars[arg.0].iter().zip(layouts[arg.0].iter()) {
                        let v = builder.use_var(var);
                        let raw = pack_slot_to_i64(&mut builder, v, ty);
                        store_slot(&mut builder, ctx_ptr, OFF_ARG_SLOTS, a_off * 8, raw);
                        a_off += 1;
                    }
                }
                let id_val = builder.ins().iconst(types::I32, i64::from(call_id));
                let call_inst = helpers.call_host_call(&mut builder, &[ctx_ptr, id_val]);
                let status = builder.inst_results(call_inst)[0];

                let ready_blk = builder.create_block();
                let check_park_blk = builder.create_block();
                let park_blk = builder.create_block();
                let cont_blk = builder.create_block();

                builder
                    .ins()
                    .brif(status, check_park_blk, &[], ready_blk, &[]);

                // Non-zero status: check `STATUS_PROC_PARKED` vs real fault.
                builder.switch_to_block(check_park_blk);
                let is_park =
                    builder
                        .ins()
                        .icmp_imm(IntCC::Equal, status, i64::from(STATUS_PROC_PARKED));
                builder
                    .ins()
                    .brif(is_park, park_blk, &[], fault_block, &[status]);

                // Park block: spill only non-constant live registers across this suspend site.
                builder.switch_to_block(park_blk);
                fuel.write_abi(&mut builder, ctx_ptr);
                if site.ckpt_words > 0 {
                    let ckpt_ptr = builder.ins().load(
                        ptr_ty,
                        MemFlags::trusted(),
                        ctx_ptr,
                        OFF_PROC_CKPT_PTR,
                    );
                    let mut off = 0i32;
                    for &r in &site.ckpt_regs {
                        for (&var, &ty) in reg_vars[r.0].iter().zip(layouts[r.0].iter()) {
                            let v = builder.use_var(var);
                            let raw = pack_slot_to_i64(&mut builder, v, ty);
                            builder
                                .ins()
                                .store(MemFlags::trusted(), raw, ckpt_ptr, off * 8);
                            off += 1;
                        }
                    }
                }
                let len_v = builder
                    .ins()
                    .iconst(types::I32, site.ckpt_words as i64);
                let sid_v = builder.ins().iconst(types::I32, i64::from(site.site_id));
                builder
                    .ins()
                    .store(MemFlags::trusted(), len_v, ctx_ptr, OFF_PROC_CKPT_LEN);
                builder
                    .ins()
                    .store(MemFlags::trusted(), sid_v, ctx_ptr, OFF_PROC_RESUME_SITE);
                let ret_p = builder
                    .ins()
                    .iconst(types::I8, i64::from(STATUS_PROC_PARKED));
                builder.ins().return_(&[ret_p]);

                // Immediate ready path (`status == 0`).
                builder.switch_to_block(ready_blk);
                if let Some(d) = dest {
                    let ret_base = slot_base(&mut builder, ctx_ptr, OFF_RET_SLOTS);
                    for (i, (&ty, &var)) in
                        layouts[d.0].iter().zip(reg_vars[d.0].iter()).enumerate()
                    {
                        let raw = builder.ins().load(
                            types::I64,
                            MemFlags::trusted(),
                            ret_base,
                            (i as i32) * 8,
                        );
                        let unpacked = unpack_slot_from_i64(&mut builder, raw, ty);
                        builder.def_var(var, unpacked);
                    }
                }
                builder.ins().jump(cont_blk, &[]);

                // Resume entry block (`proc_resume_site == site.site_id`).
                builder.switch_to_block(resume_blks[s_idx]);
                for &cr in &site.const_regs {
                    let pc = pure_consts[cr.0].as_ref().unwrap();
                    emit_rematerialized_const(&mut builder, pc, &layouts[cr.0], &reg_vars[cr.0]);
                }
                if site.ckpt_words > 0 {
                    let r_ckpt_ptr = builder.ins().load(
                        ptr_ty,
                        MemFlags::trusted(),
                        ctx_ptr,
                        OFF_PROC_CKPT_PTR,
                    );
                    let mut r_off = 0i32;
                    for &r in &site.ckpt_regs {
                        for (&var, &ty) in reg_vars[r.0].iter().zip(layouts[r.0].iter()) {
                            let raw = builder.ins().load(
                                types::I64,
                                MemFlags::trusted(),
                                r_ckpt_ptr,
                                r_off * 8,
                            );
                            let unpacked = unpack_slot_from_i64(&mut builder, raw, ty);
                            builder.def_var(var, unpacked);
                            r_off += 1;
                        }
                    }
                }
                if let Some(d) = dest {
                    let ret_base = slot_base(&mut builder, ctx_ptr, OFF_RET_SLOTS);
                    for (i, (&ty, &var)) in
                        layouts[d.0].iter().zip(reg_vars[d.0].iter()).enumerate()
                    {
                        let raw = builder.ins().load(
                            types::I64,
                            MemFlags::trusted(),
                            ret_base,
                            (i as i32) * 8,
                        );
                        let unpacked = unpack_slot_from_i64(&mut builder, raw, ty);
                        builder.def_var(var, unpacked);
                    }
                }
                builder.ins().jump(cont_blk, &[]);

                builder.switch_to_block(cont_blk);
                continue;
            }

            match op {
                Op::Call { name, args, .. } | Op::CallUnit { name, args }
                    if print_builtin_kind(name).is_some() =>
                {
                    let pkind = print_builtin_kind(name).unwrap();
                    let arg_reg = args[0];
                    let v0 = builder.use_var(reg_vars[arg_reg.0][0]);
                    let packed = pack_slot_to_i64(&mut builder, v0, layouts[arg_reg.0][0]);
                    let kv = builder.ins().iconst(types::I8, i64::from(pkind));
                    helpers.call_print(&mut builder, &[ctx_ptr, kv, packed]);
                    let fault = builder
                        .ins()
                        .load(types::I32, MemFlags::trusted(), ctx_ptr, OFF_FAULT);
                    let has_fault = builder.ins().icmp_imm(IntCC::NotEqual, fault, 0);
                    let cont = builder.create_block();
                    let fcode = builder.ins().ireduce(types::I8, fault);
                    builder
                        .ins()
                        .brif(has_fault, fault_block, &[fcode], cont, &[]);
                    builder.switch_to_block(cont);
                    if let Op::Call { dest, .. } = op {
                        for (&ty, &var) in layouts[dest.0].iter().zip(reg_vars[dest.0].iter()) {
                            let z = zero_clif_val(&mut builder, ty);
                            builder.def_var(var, z);
                        }
                    }
                }
                Op::Call { name, args, .. } | Op::CallUnit { name, args }
                    if host_call::recognizes(name) =>
                {
                    let dest = match op {
                        Op::Call { dest, .. } => Some(*dest),
                        _ => None,
                    };
                    let move_mask = vector_plan
                        .as_ref()
                        .map_or(0u64, |vp| vp.call_move_mask(b_idx, op_idx));
                    let call_id =
                        host_call::intern(host_calls, name, func, args, dest, move_mask)?;
                    let mut a_off = 0i32;
                    for &arg in args {
                        for (&var, &ty) in reg_vars[arg.0].iter().zip(layouts[arg.0].iter()) {
                            let v = builder.use_var(var);
                            let raw = pack_slot_to_i64(&mut builder, v, ty);
                            store_slot(&mut builder, ctx_ptr, OFF_ARG_SLOTS, a_off * 8, raw);
                            a_off += 1;
                        }
                    }
                    let id_val = builder.ins().iconst(types::I32, i64::from(call_id));
                    let call_inst = helpers.call_host_call(&mut builder, &[ctx_ptr, id_val]);
                    let status = builder.inst_results(call_inst)[0];
                    let next = builder.create_block();
                    builder.ins().brif(status, fault_block, &[status], next, &[]);
                    builder.switch_to_block(next);
                    if let Some(d) = dest {
                        let ret_base = slot_base(&mut builder, ctx_ptr, OFF_RET_SLOTS);
                        for (i, (&ty, &var)) in
                            layouts[d.0].iter().zip(reg_vars[d.0].iter()).enumerate()
                        {
                            let raw = builder.ins().load(
                                types::I64,
                                MemFlags::trusted(),
                                ret_base,
                                (i as i32) * 8,
                            );
                            let unpacked = unpack_slot_from_i64(&mut builder, raw, ty);
                            builder.def_var(var, unpacked);
                        }
                    }
                }
                Op::Call { dest, name, args } => {
                    for &arg in args {
                        regs_scratch[arg.0].clear();
                        for &var in &reg_vars[arg.0] {
                            regs_scratch[arg.0].push(builder.use_var(var));
                        }
                    }
                    if scalar_trees.contains(name.as_str()) {
                        start_scalar_tree(&mut builder, ctx_ptr, next_rem);
                    }
                    let z8 = builder.ins().iconst(types::I8, 0);
                    builder
                        .ins()
                        .store(MemFlags::trusted(), z8, ctx_ptr, OFF_PROC_ALLOW_YIELD);
                    let call_inst = call_function(
                        &mut builder,
                        fuel,
                        ctx_ptr,
                        next_rem,
                        callee_refs[name],
                        args,
                        &regs_scratch,
                    );
                    let o8 = builder.ins().iconst(types::I8, 1);
                    builder
                        .ins()
                        .store(MemFlags::trusted(), o8, ctx_ptr, OFF_PROC_ALLOW_YIELD);
                    let res: Vec<ClifVal> = builder.inst_results(call_inst).to_vec();
                    let st = call_fault(&mut builder, res[0]);
                    let failed = builder.ins().icmp_imm(IntCC::NotEqual, st, 0);
                    let cont = builder.create_block();
                    builder.ins().brif(failed, fault_block, &[st], cont, &[]);
                    builder.switch_to_block(cont);

                    let dest_slots = &layouts[dest.0];
                    if builder.func.dfg.value_type(res[0]) == types::I16 {
                        let byte = builder.ins().ireduce(types::I8, res[0]);
                        builder.def_var(reg_vars[dest.0][0], byte);
                        builder.def_var(reg_vars[dest.0][1], res[1]);
                    } else if res.len() == 2
                        && dest_slots.len() == 1
                        && dest_slots[0] == types::I64
                    {
                        builder.def_var(reg_vars[dest.0][0], res[1]);
                    } else {
                        for (i, (&ty, &var)) in
                            dest_slots.iter().zip(reg_vars[dest.0].iter()).enumerate()
                        {
                            let raw =
                                load_slot(&mut builder, ctx_ptr, OFF_RET_SLOTS, (i as i32) * 8);
                            let unpacked = unpack_slot_from_i64(&mut builder, raw, ty);
                            builder.def_var(var, unpacked);
                        }
                    }
                }
                Op::CallUnit { name, args } => {
                    for &arg in args {
                        regs_scratch[arg.0].clear();
                        for &var in &reg_vars[arg.0] {
                            regs_scratch[arg.0].push(builder.use_var(var));
                        }
                    }
                    if scalar_trees.contains(name.as_str()) {
                        start_scalar_tree(&mut builder, ctx_ptr, next_rem);
                    }
                    let z8 = builder.ins().iconst(types::I8, 0);
                    builder
                        .ins()
                        .store(MemFlags::trusted(), z8, ctx_ptr, OFF_PROC_ALLOW_YIELD);
                    let call_inst = call_function(
                        &mut builder,
                        fuel,
                        ctx_ptr,
                        next_rem,
                        callee_refs[name],
                        args,
                        &regs_scratch,
                    );
                    let o8 = builder.ins().iconst(types::I8, 1);
                    builder
                        .ins()
                        .store(MemFlags::trusted(), o8, ctx_ptr, OFF_PROC_ALLOW_YIELD);
                    let ctrl = builder.inst_results(call_inst)[0];
                    let st = call_fault(&mut builder, ctrl);
                    let failed = builder.ins().icmp_imm(IntCC::NotEqual, st, 0);
                    let cont = builder.create_block();
                    builder.ins().brif(failed, fault_block, &[st], cont, &[]);
                    builder.switch_to_block(cont);
                }
                other => {
                    for u in celc_mir::nested::operand_iter(other) {
                        regs_scratch[u.0].clear();
                        for &var in &reg_vars[u.0] {
                            regs_scratch[u.0].push(builder.use_var(var));
                        }
                    }
                    let moved = vector_plan
                        .as_ref()
                        .is_some_and(|p| p.moves_update_source(b_idx, op_idx));
                    lower_op(
                        &mut builder,
                        func,
                        other,
                        &mut regs_scratch,
                        &const_ints,
                        ctx_ptr,
                        fault_block,
                        &mut helpers,
                        moved,
                        const_texts,
                        const_bytes,
                        clone_shapes,
                        super::ops::IndexRead::default(),
                    )?;
                    for d in celc_mir::nested::defined_register_iter(other) {
                        for (&var, &val) in reg_vars[d.0].iter().zip(regs_scratch[d.0].iter()) {
                            builder.def_var(var, val);
                        }
                    }
                }
            }
        }

        let mut emit_phi_args = |builder: &mut FunctionBuilder,
                                 target: usize,
                                 clone_shapes: &mut Vec<ValueShape>|
         -> Result<Vec<ClifVal>, String> {
            let mut out = Vec::new();
            let copy_dests = copies.get(&(b_idx, target));
            for (dest, sources) in &block_phis[target] {
                let src = sources
                    .iter()
                    .find(|(pred, _)| pred.0 == b_idx)
                    .map(|(_, r)| *r)
                    .ok_or_else(|| format!("missing phi source {b_idx} -> {target}"))?;
                let src_vals: Vec<ClifVal> =
                    reg_vars[src.0].iter().map(|&v| builder.use_var(v)).collect();
                if copy_dests.is_some_and(|dests| dests.contains(dest)) {
                    let cloned = lower_clone_value(
                        builder,
                        &func.kinds[dest.0],
                        &src_vals,
                        ctx_ptr,
                        fault_block,
                        &mut helpers,
                        clone_shapes,
                    )?;
                    out.extend_from_slice(&cloned);
                } else {
                    out.extend_from_slice(&src_vals);
                }
            }
            Ok(out)
        };

        match &mir_block.exit {
            Some(Exit::Jump(target)) => {
                let args = emit_phi_args(&mut builder, target.0, clone_shapes)?;
                builder.ins().jump(mir_blocks[target.0], &args);
            }
            Some(Exit::Branch {
                condition,
                yes,
                no,
            }) => {
                let cond = builder.use_var(reg_vars[condition.0][0]);
                if yes.0 == no.0 {
                    let args = emit_phi_args(&mut builder, yes.0, clone_shapes)?;
                    builder.ins().jump(mir_blocks[yes.0], &args);
                } else {
                    let yes_args = emit_phi_args(&mut builder, yes.0, clone_shapes)?;
                    let no_args = emit_phi_args(&mut builder, no.0, clone_shapes)?;
                    builder.ins().brif(
                        cond,
                        mir_blocks[yes.0],
                        &yes_args,
                        mir_blocks[no.0],
                        &no_args,
                    );
                }
            }
            Some(Exit::Return(_) | Exit::ReturnUnit) => {
                fuel.write_abi(&mut builder, ctx_ptr);
                let ok = builder.ins().iconst(types::I8, 0);
                builder.ins().return_(&[ok]);
            }
            Some(Exit::Trap) | None => {
                let code = builder.ins().iconst(types::I8, i64::from(FAULT_TRAP));
                builder.ins().jump(fault_block, &[code]);
            }
            Some(Exit::ReturnCaptured { .. }) => {
                return Err("unexpected ReturnCaptured in stackless proc".into());
            }
        }
    }

    builder.seal_all_blocks();
    builder.finalize();

    module
        .define_function(internal_id, ctx)
        .map_err(|e| format!("define stackless fn {tag}: {e}"))?;
    let stack_bytes = (ctx.func.sized_stack_slots.values().map(|s| s.size as usize).sum::<usize>()
        + 512)
        .next_power_of_two();
    module.clear_context(ctx);
    Ok(Some((tramp_id, param_words, max_ckpt_words, stack_bytes)))
}

// ---------------------------------------------------------------------------
// Re-entrant Worker-TLS Warm `ProcJitRunner` (0 Per-Hop Allocations)
// ---------------------------------------------------------------------------

const TLS_PROC_RUNNER_POOL_CAP: usize = 4;

fn dummy_stack_plan() -> &'static stack::StackPlan {
    static DUMMY: std::sync::OnceLock<stack::StackPlan> = std::sync::OnceLock::new();
    DUMMY.get_or_init(|| {
        let mut frames = HashMap::new();
        frames.insert("proc", 1024usize);
        let mut plans = stack::StackPlan::for_entries(&HashMap::new(), &frames);
        plans.remove("proc").unwrap()
    })
}

struct ProcJitRunner {
    scratch_storage: Box<[u64]>,
    ckpt_storage: Box<[u64]>,
    bound_table_ptr: usize,
    ctx: JitContext<'static>,
}

impl ProcJitRunner {
    fn new(min_scratch_words: usize, min_ckpt_words: usize) -> Box<Self> {
        let scratch_len = min_scratch_words.max(256);
        let mut scratch_storage = vec![0u64; scratch_len].into_boxed_slice();
        let ckpt_len = min_ckpt_words.max(64);
        let mut ckpt_storage = vec![0u64; ckpt_len].into_boxed_slice();
        let ckpt_ptr = ckpt_storage.as_mut_ptr();

        let quarter = scratch_len / 4;
        let (a, r1) = scratch_storage.split_at_mut(quarter);
        let (b, r2) = r1.split_at_mut(quarter);
        let (c, d) = r2.split_at_mut(quarter);
        let arg_slots: slots::Slots<'static> =
            unsafe { std::mem::transmute::<slots::Slots<'_>, slots::Slots<'static>>(a.into()) };
        let ret_slots: slots::Slots<'static> =
            unsafe { std::mem::transmute::<slots::Slots<'_>, slots::Slots<'static>>(b.into()) };
        let vec_tmp: slots::Slots<'static> =
            unsafe { std::mem::transmute::<slots::Slots<'_>, slots::Slots<'static>>(c.into()) };
        let map_key_tmp: slots::Slots<'static> =
            unsafe { std::mem::transmute::<slots::Slots<'_>, slots::Slots<'static>>(d.into()) };

        let binaries = binary::BinaryPool::new();
        let binary_headers: Vec<vec::VecHeader<u8>> = Vec::new();
        let binary_headers_ptr = binary_headers.as_ptr();
        let binary_caps: Vec<u64> = Vec::new();
        let binary_caps_ptr = binary_caps.as_ptr();
        let vecs: Vec<vec::JitVec> = Vec::new();
        let vec_headers: Vec<vec::JitVecHeader> = Vec::new();
        let vec_headers_ptr = vec_headers.as_ptr();
        let maps: Vec<map::JitMap> = Vec::new();
        let map_scalar_headers: Vec<map::ScalarMapHeader> = Vec::new();
        let map_scalar_headers_ptr = map_scalar_headers.as_ptr();
        let heap_cells = heap_cells::Cells::empty();
        let heap_inline_ptr = std::ptr::null_mut();
        let heap_meta_ptr = std::ptr::null_mut();
        let heap_cells_cap = 0;
        let heap_pure_cap = 0;
        let cons_cells_ptr = std::ptr::null_mut();
        let cons_bytes_cap = 0;

        let ctx = JitContext {
            slice_fuel: 0,
            stack_floor: 0,
            peak_depth: 256,
            call_rem_depth: 256,
            fault: FAULT_NONE,
            _pad: 0,
            heap_bytes: 0,
            max_memory_bytes: usize::MAX,
            peak_heap_bytes: 0,
            scalar_next_depth: 0,
            scalar_peak_bytes: 0,
            cached_atomic_id: 0,
            cached_atomic_closed_ptr: std::ptr::null(),
            cached_atomic_val_ptr: std::ptr::null(),
            vec_headers_ptr,
            map_scalar_headers_ptr,
            binary_headers_ptr,
            binary_caps_ptr,
            heap_inline_ptr,
            heap_meta_ptr,
            heap_cells_len: 0,
            heap_cells_cap,
            heap_pure_prefix: 0,
            heap_pure_cap,
            heap_pure_base_len: 0,
            cons_cells_ptr,
            cons_bytes_len: 16,
            cons_bytes_cap,
            cons_bytes_base: 16,
            host_cells_ptr: std::ptr::null_mut(),
            host_cells_len: 0,
            host_cells_cap: 0,
            text_fast_handle: u64::MAX,
            text_fast_ptr: std::ptr::null_mut(),
            text_fast_len: 0,
            text_fast_cap: 0,
            scratch_vec_handle: u64::MAX,
            scratch_vec_slots: 0,
            scratch_vec_slots2: 0,
            scratch_vec_handle2: u64::MAX,
            wide_tmp: [0; 2],
            arg_slots,
            ret_slots,
            vec_tmp,
            map_key_tmp,
            stack_plan: dummy_stack_plan(),
            max_depth: 256,
            fuel_used: 0,
            quantum_limit: 4000,
            slice_granted: 4000,
            cancel_ptr: std::ptr::null(),
            has_deadline: false,
            deadline: *DUMMY_DEADLINE.get_or_init(Instant::now),
            binaries,
            binary_headers,
            binary_caps,
            pinned_binary_buffers: Vec::new(),
            vecs,
            vec_headers,
            maps,
            map_scalar_headers,
            recycled_multi_map: None,
            recycled_vec: None,
            heap_cells,
            heap_cell_words: ArenaVec::new_in(Arena),
            host_cells: Vec::new(),
            host_vm_cells: HashMap::new(),
            host_heap_ops: std::ptr::null(),
            host_calls: std::ptr::null(),
            const_texts: std::ptr::null(),
            const_bytes: std::ptr::null(),
            ephemeral_blob_bufs: [Vec::new(), Vec::new()],
            scratch_bin_handles: [u64::MAX, u64::MAX],
            clone_plans: std::ptr::null(),
            texts: text::TextArena::new(),
            borrowed_texts: [BorrowedText::EMPTY; 8],
            borrowed_texts_len: 0,
            allow_borrowed_entry_texts: false,
            map_strings: indexmap::IndexSet::new(),
            string_key_cache: [None; map::KEY_CACHE_SIZE],
            output: Vec::new(),
            max_output_bytes: usize::MAX,
            codec_error: None,
            table_point_host: None,
            cached_table: None,
            cached_table_id: 0,
            table_slot_cell: None,
            pdict_cell: None,
            table_registry: None,
            cached_atomic: None,
            last_atomic_miss_id: 0,
            used_resumable_bridge: false,
            cancel: None,
            resumable_host: None,
            bridge_error: None,
            native_frames: Vec::new(),
            fiber_yielder: std::ptr::null(),
            last_yield_fuel: 0,
            in_fiber: false,
            runtime_clone_plans: Vec::new(),
            cached_mutex_scope: None,
            cached_mutex: None,
            io_invocation: 1,
            io_ordinal: 0,
            io_version: 1,
            io_release: [0u8; 32],
            io_read_bin_slots: [None; 4],
            proc_ckpt_ptr: ckpt_ptr,
            proc_resume_site: 0,
            proc_ckpt_len: 0,
            stackless_proc_mode: true,
            proc_allow_yield: true,
        };

        Box::new(Self {
            scratch_storage,
            ckpt_storage,
            bound_table_ptr: 0,
            ctx,
        })
    }

    #[inline]
    fn bind_table(&mut self, table: &StacklessProcTable, need_ckpt: usize) {
        if need_ckpt > self.ckpt_storage.len() {
            self.ckpt_storage = vec![0u64; need_ckpt.next_power_of_two()].into_boxed_slice();
            self.ctx.proc_ckpt_ptr = self.ckpt_storage.as_mut_ptr();
        }
        let t_ptr = (table as *const StacklessProcTable) as usize;
        if self.bound_table_ptr == t_ptr {
            return;
        }
        let needed_scratch = table.scratch.words();
        if needed_scratch > self.scratch_storage.len() {
            self.scratch_storage =
                vec![0u64; needed_scratch.next_power_of_two()].into_boxed_slice();
        }
        let [a, b, c, d] = table
            .scratch
            .split(&mut self.scratch_storage[..needed_scratch]);
        self.ctx.arg_slots =
            unsafe { std::mem::transmute::<slots::Slots<'_>, slots::Slots<'static>>(a) };
        self.ctx.ret_slots =
            unsafe { std::mem::transmute::<slots::Slots<'_>, slots::Slots<'static>>(b) };
        self.ctx.vec_tmp =
            unsafe { std::mem::transmute::<slots::Slots<'_>, slots::Slots<'static>>(c) };
        self.ctx.map_key_tmp =
            unsafe { std::mem::transmute::<slots::Slots<'_>, slots::Slots<'static>>(d) };
        self.ctx.host_heap_ops = &table.host_heap_ops;
        self.ctx.host_calls = &table.host_calls;
        self.ctx.const_texts = &table.const_texts;
        self.ctx.const_bytes = &table.const_bytes;
        self.ctx.clone_plans = &table.clone_plans;
        self.bound_table_ptr = t_ptr;
    }

    #[inline]
    fn scrub_turn(&mut self) {
        self.ctx.table_point_host = None;
        self.ctx.pdict_cell = None;
        self.ctx.table_slot_cell = None;
        self.ctx.table_registry = None;
        self.ctx.cancel_ptr = std::ptr::null();
        self.ctx.cancel = None;
        if self.ctx.cached_table_id != 0 || self.ctx.cached_table.is_some() {
            self.ctx.cached_table = None;
            self.ctx.cached_table_id = 0;
        }
        if self.ctx.cached_atomic_id != 0 || self.ctx.cached_atomic.is_some() {
            self.ctx.cached_atomic = None;
            self.ctx.cached_atomic_id = 0;
            self.ctx.cached_atomic_closed_ptr = std::ptr::null();
            self.ctx.cached_atomic_val_ptr = std::ptr::null();
        }
        if self.ctx.cached_mutex.is_some() || self.ctx.cached_mutex_scope.is_some() {
            self.ctx.cached_mutex = None;
            self.ctx.cached_mutex_scope = None;
        }
        if !self.ctx.texts.is_empty() {
            self.ctx.sync_text_fast();
            self.ctx.texts.clear();
            self.ctx.text_fast_handle = u64::MAX;
            self.ctx.text_fast_ptr = std::ptr::null_mut();
            self.ctx.text_fast_len = 0;
            self.ctx.text_fast_cap = 0;
        }
        if self.ctx.binaries.len() != 0 {
            self.ctx.binaries = binary::BinaryPool::new();
            self.ctx.binary_headers.clear();
            self.ctx.binary_caps.clear();
            self.ctx.binary_headers_ptr = self.ctx.binary_headers.as_ptr();
            self.ctx.binary_caps_ptr = self.ctx.binary_caps.as_ptr();
            self.ctx.pinned_binary_buffers.clear();
        }
        if !self.ctx.vecs.is_empty() {
            self.ctx.vecs.clear();
            self.ctx.vec_headers.clear();
            self.ctx.vec_headers_ptr = self.ctx.vec_headers.as_ptr();
        }
        if !self.ctx.maps.is_empty() {
            self.ctx.maps.clear();
            self.ctx.map_scalar_headers.clear();
            self.ctx.map_scalar_headers_ptr = self.ctx.map_scalar_headers.as_ptr();
        }
        if !self.ctx.map_strings.is_empty() {
            self.ctx.map_strings.clear();
            self.ctx.string_key_cache = [None; map::KEY_CACHE_SIZE];
        }
        if self.ctx.heap_cells_len != 0 || self.ctx.cons_bytes_len != 16 {
            self.ctx.heap_cells.inline_data.clear();
            self.ctx.heap_cells.meta.clear();
            self.ctx.heap_cells.cons_data.truncate(1);
            self.ctx.heap_cells_len = 0;
            self.ctx.heap_pure_prefix = 0;
            self.ctx.heap_pure_base_len = 0;
            self.ctx.cons_bytes_len = 16;
            self.ctx.cons_bytes_base = 16;
        }
        if !self.ctx.runtime_clone_plans.is_empty() {
            self.ctx.runtime_clone_plans.clear();
        }
    }
}

thread_local! {
    #[allow(clippy::vec_box)]
    static TLS_PROC_JIT_RUNNERS: RefCell<Vec<Box<ProcJitRunner>>> = const { RefCell::new(Vec::new()) };
}

struct RunnerCheckoutGuard(Option<Box<ProcJitRunner>>);

impl Drop for RunnerCheckoutGuard {
    #[inline]
    fn drop(&mut self) {
        if let Some(mut runner) = self.0.take() {
            runner.scrub_turn();
            let _ = TLS_PROC_JIT_RUNNERS.try_with(|pool| {
                let mut pool = pool.borrow_mut();
                if pool.len() < TLS_PROC_RUNNER_POOL_CAP {
                    pool.push(runner);
                }
            });
        }
    }
}

pub(crate) enum StacklessTurnExit {
    Completed,
    Parked { resume_site: u16 },
    Yielded { resume_site: u16 },
    Failed(EvalError),
}

pub(crate) struct StacklessTurnReport {
    pub(crate) exit: StacklessTurnExit,
    pub(crate) fuel_used: u64,
    pub(crate) max_depth: usize,
    pub(crate) peak_memory_bytes: usize,
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn run_stackless_proc_turn<FSave, FOut>(
    table: &StacklessProcTable,
    entry: &StacklessProcEntry,
    resume_site: u16,
    saved_or_param_words: &[u64],
    wakeup_reply_words: Option<&[u64]>,
    quantum_budget: u64,
    max_depth: usize,
    max_memory_bytes: usize,
    max_output_bytes: usize,
    cancel: Option<&Arc<AtomicBool>>,
    deadline: Option<Instant>,
    host: &dyn DirectSendHost,
    save_ckpt: FSave,
    take_output: FOut,
) -> StacklessTurnReport
where
    FSave: FnOnce(&[u64]),
    FOut: FnOnce(&[u8]),
{
    let runner_box = TLS_PROC_JIT_RUNNERS
        .try_with(|pool| pool.borrow_mut().pop())
        .ok()
        .flatten()
        .unwrap_or_else(|| ProcJitRunner::new(table.scratch.words(), entry.max_ckpt_words));
    let mut guard = RunnerCheckoutGuard(Some(runner_box));
    let runner = guard.0.as_mut().unwrap();

    runner.bind_table(table, entry.max_ckpt_words);

    if resume_site == 0 {
        let n = saved_or_param_words.len();
        runner.ctx.arg_slots[..n].copy_from_slice(saved_or_param_words);
    } else {
        let n = saved_or_param_words.len();
        if n > 0 {
            runner.ckpt_storage[..n].copy_from_slice(saved_or_param_words);
        }
        if let Some(rep) = wakeup_reply_words {
            if !rep.is_empty() {
                runner.ctx.ret_slots[..rep.len()].copy_from_slice(rep);
            }
        }
    }

    let depth_u64 = (max_depth.max(1)) as u64;
    let init_slice = quantum_budget.clamp(1, FUEL_SLICE as u64) as i64;
    {
        let ctx = &mut runner.ctx;
        ctx.proc_resume_site = u32::from(resume_site);
        ctx.proc_ckpt_len = 0;
        ctx.stackless_proc_mode = true;
        ctx.proc_allow_yield = true;
        ctx.fault = FAULT_NONE;
        ctx.fuel_used = 0;
        ctx.quantum_limit = quantum_budget.max(1);
        ctx.slice_granted = init_slice;
        ctx.slice_fuel = init_slice;
        ctx.max_depth = depth_u64;
        ctx.peak_depth = depth_u64;
        ctx.call_rem_depth = depth_u64;
        ctx.scalar_next_depth = depth_u64;
        ctx.heap_bytes = 0;
        ctx.peak_heap_bytes = entry.frame_bytes;
        ctx.scalar_peak_bytes = 0;
        ctx.max_memory_bytes = max_memory_bytes;
        ctx.max_output_bytes = max_output_bytes;
        ctx.io_invocation = 1;
        ctx.io_ordinal = 0;

        ctx.table_point_host = Some(unsafe {
            std::mem::transmute::<&dyn DirectSendHost, &'static dyn DirectSendHost>(host)
        });
        ctx.pdict_cell = host.pdict_cell().map(|c| unsafe {
            std::mem::transmute::<
                &RefCell<Option<Box<crate::process_dict::Dictionary>>>,
                &'static RefCell<Option<Box<crate::process_dict::Dictionary>>>,
            >(c)
        });
        ctx.table_slot_cell = host.table_slot_cell().map(|c| unsafe {
            std::mem::transmute::<
                &RefCell<Option<crate::concurrent::TableSlot>>,
                &'static RefCell<Option<crate::concurrent::TableSlot>>,
            >(c)
        });
        ctx.table_registry = host.table_registry_owner().map(|(owner, reg)| {
            (
                owner,
                unsafe {
                    std::mem::transmute::<
                        &crate::concurrent::Registry,
                        &'static crate::concurrent::Registry,
                    >(reg)
                },
            )
        });
        ctx.cancel_ptr = cancel.map_or(std::ptr::null(), |a| a.as_ref() as *const AtomicBool);
        ctx.has_deadline = deadline.is_some();
        if let Some(dl) = deadline {
            ctx.deadline = dl;
        }
        ctx.stack_plan = unsafe {
            std::mem::transmute::<&stack::StackPlan, &'static stack::StackPlan>(
                entry.native_stack.as_ref(),
            )
        };
    }

    let raw_status = if entry.acyclic_stack_ok {
        runner.ctx.stack_floor = 0;
        unsafe { (entry.trampoline)(&mut runner.ctx, depth_u64) }
    } else {
        let avail = stacker::remaining_stack().unwrap_or(512 * 1024);
        entry
            .native_stack
            .run(&mut runner.ctx, entry.trampoline, avail)
    };

    let tail = (runner.ctx.slice_granted as i128 - runner.ctx.slice_fuel as i128).max(0) as u64;
    let fuel_used = runner.ctx.fuel_used.saturating_add(tail).max(1);
    let max_depth_used = depth_u64.saturating_sub(runner.ctx.peak_depth).max(1) as usize;
    let peak_memory_bytes = runner
        .ctx
        .peak_heap_bytes
        .max(runner.ctx.heap_bytes)
        .max(entry.frame_bytes);

    if !runner.ctx.output.is_empty() {
        take_output(&runner.ctx.output);
        runner.ctx.output.clear();
    }

    let status_u8 = raw_status as u8;
    let exit = if status_u8 == STATUS_PROC_PARKED && runner.ctx.fault == FAULT_NONE {
        let n = runner.ctx.proc_ckpt_len as usize;
        let site = runner.ctx.proc_resume_site as u16;
        save_ckpt(&runner.ckpt_storage[..n]);
        StacklessTurnExit::Parked {
            resume_site: site,
        }
    } else if status_u8 == STATUS_PROC_YIELDED && runner.ctx.fault == FAULT_NONE {
        let n = runner.ctx.proc_ckpt_len as usize;
        let site = runner.ctx.proc_resume_site as u16;
        save_ckpt(&runner.ckpt_storage[..n]);
        StacklessTurnExit::Yielded {
            resume_site: site,
        }
    } else if raw_status == 0 && runner.ctx.fault == FAULT_NONE {
        StacklessTurnExit::Completed
    } else {
        let fault_code = if runner.ctx.fault != FAULT_NONE {
            runner.ctx.fault
        } else {
            raw_status as u32
        };
        let err = match fault_code {
            FAULT_ARITHMETIC => EvalError::Runtime(Fault::Arithmetic),
            FAULT_WRONG_VARIANT => EvalError::Runtime(Fault::WrongVariant),
            FAULT_TRAP => EvalError::Runtime(Fault::ExplicitTrap),
            FAULT_DEPTH => EvalError::DepthExceeded,
            FAULT_CANCELLED => EvalError::Cancelled,
            FAULT_DEADLINE => EvalError::DeadlineExceeded,
            FAULT_MEMORY => EvalError::MemoryExceeded,
            FAULT_INVALID_VALUE => {
                EvalError::InvalidValue("invalid value in stackless JIT process".into())
            }
            FAULT_OUTPUT => EvalError::OutputExceeded,
            FAULT_CODEC => EvalError::InvalidValue(runner.ctx.codec_error.take().unwrap_or_default()),
            FAULT_HOST_CALL => {
                EvalError::InvalidPlan(runner.ctx.codec_error.take().unwrap_or_default())
            }
            FAULT_BRIDGE => runner
                .ctx
                .bridge_error
                .take()
                .unwrap_or(EvalError::Runtime(Fault::ExplicitTrap)),
            _ => EvalError::Runtime(Fault::ExplicitTrap),
        };
        StacklessTurnExit::Failed(err)
    };

    StacklessTurnReport {
        exit,
        fuel_used,
        max_depth: max_depth_used,
        peak_memory_bytes,
    }
}
