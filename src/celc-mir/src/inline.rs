//! Small module helper inlining pass on lowered Typed MIR.
//!
//! Targets small, non-recoverable, call-free helper functions (single-block or
//! small acyclic multi-block CFGs) whose signature touches at least one heap
//! container (`Vector`, `Map`, `Binary`, `HeapText`, or aggregate containing
//! one). Scalar and flat-record leaf helpers are intentionally preserved for
//! `resumable_jit`'s inline leaf specialization.

use crate::nested::{defined_register_iter, BasicBlock, Block, Exit, Function, Op, Reg};
use crate::sum_layout::ValueShape;
use std::collections::HashMap;

const MAX_INLINE_BLOCKS: usize = 12;
const MAX_INLINE_OPS: usize = 56;
const MAX_CALLER_BLOCKS: usize = 512;
const MAX_CALLER_REGS: usize = 2048;

#[derive(Clone)]
struct CalleePlan {
    function: Function,
    single_return: Option<Reg>,
}

fn inline_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| {
        !matches!(
            std::env::var("CEL_MIR_INLINE").as_deref(),
            Ok("0" | "false" | "FALSE" | "off" | "OFF")
        )
    })
}

fn contains_heap_container(shape: &ValueShape) -> bool {
    match shape {
        ValueShape::Vector(_)
        | ValueShape::Map(_)
        | ValueShape::Binary
        | ValueShape::HeapText
        | ValueShape::Array(_, _)
        | ValueShape::Slice(_) => true,
        ValueShape::Struct { fields, .. } => {
            fields.iter().any(|(_, field)| contains_heap_container(field))
        }
        ValueShape::Option(inner) => contains_heap_container(inner),
        ValueShape::Result(ok, err) => {
            contains_heap_container(ok) || contains_heap_container(err)
        }
        ValueShape::Enum { variants, .. } => variants
            .iter()
            .any(|(_, payload)| payload.as_ref().is_some_and(contains_heap_container)),
        _ => false,
    }
}

fn is_inlinable_module_helper(name: &str) -> bool {
    if name.contains("::")
        || crate::codecs::is_builtin(name)
        || crate::heap_codec::is_builtin(name)
        || celc_parser::runtime_primitives::is_builtin(name)
    {
        return false;
    }
    name.starts_with("__cel_mod_") || name.starts_with("__cel_mono___cel_mod_") || name.starts_with("__cel_codec_fn_")
}

fn is_inlinable_builtin_call(name: &str) -> bool {
    crate::codecs::is_builtin(name)
        || crate::heap_codec::is_builtin(name)
        || celc_parser::runtime_primitives::is_builtin(name)
        || name.starts_with("std::")
        || (name.starts_with("__cel_owned_async_") && name != "__cel_owned_async_sleep_ms")
}

fn is_acyclic_and_fully_reachable(f: &Function) -> bool {
    let n = f.blocks.len();
    let mut state = vec![0u8; n]; // 0 = unvisited, 1 = visiting, 2 = visited
    let mut stack = Vec::with_capacity(n * 2);
    stack.push((0usize, false));
    while let Some((node, exiting)) = stack.pop() {
        if exiting {
            state[node] = 2;
            continue;
        }
        match state[node] {
            2 => continue,
            1 => return false, // Cycle detected
            _ => {}
        }
        state[node] = 1;
        stack.push((node, true));
        match f.blocks[node].exit.as_ref() {
            Some(Exit::Jump(b)) => {
                if b.0 >= n || state[b.0] == 1 {
                    return false;
                }
                if state[b.0] == 0 {
                    stack.push((b.0, false));
                }
            }
            Some(Exit::Branch { yes, no, .. }) => {
                for b in [yes.0, no.0] {
                    if b >= n || state[b] == 1 {
                        return false;
                    }
                    if state[b] == 0 {
                        stack.push((b, false));
                    }
                }
            }
            Some(Exit::Return(_) | Exit::Trap) => {}
            _ => return false,
        }
    }
    state.into_iter().all(|s| s == 2)
}

fn eligible_callee(f: &Function) -> Option<CalleePlan> {
    if !is_inlinable_module_helper(&f.name) {
        return None;
    }
    if f.recoverable || !f.captures.is_empty() || !f.const_tables.is_empty() {
        return None;
    }
    if f.blocks.is_empty() || f.blocks.len() > MAX_INLINE_BLOCKS {
        return None;
    }
    if f.blocks[0].operations.iter().any(|op| matches!(op, Op::Phi { .. }))
        || f.blocks.iter().any(|b| b.fault_target.is_some())
    {
        return None;
    }
    let touches_container = f.signature.parameters.iter().any(contains_heap_container)
        || f.signature.result.as_ref().is_some_and(contains_heap_container);
    if !is_acyclic_and_fully_reachable(f) {
        return None;
    }

    let mut total_ops = 0usize;
    let mut has_builtin_call = false;
    let mut returns = Vec::new();
    for block in &f.blocks {
        total_ops += block.operations.len();
        if total_ops > MAX_INLINE_OPS {
            return None;
        }
        for op in &block.operations {
            match op {
                Op::Call { name, .. } if is_inlinable_builtin_call(name) => {
                    has_builtin_call = true;
                }
                Op::Call { .. } | Op::CallUnit { .. } => return None,
                _ => {}
            }
        }
        match block.exit {
            Some(Exit::Return(reg)) => returns.push(reg),
            Some(Exit::Jump(_) | Exit::Branch { .. } | Exit::Trap) => {}
            _ => return None,
        }
    }
    if total_ops == 0 || returns.is_empty() {
        return None;
    }
    // Preserve pure scalar/flat-record leaf helpers for resumable_jit's inline leaf
    // specialization, while allowing thin single-block wrappers over runtime/std
    // primitives (e.g. tcp:recv, tcp:write, time:monotonic_ns) to inline at zero cost.
    let is_thin_builtin_wrapper = has_builtin_call && f.blocks.len() == 1 && total_ops <= 8;
    if !touches_container && !is_thin_builtin_wrapper {
        return None;
    }

    let single_return = if returns.len() == 1 {
        let ret_reg = returns[0];
        if f.parameters.contains(&ret_reg) {
            return None;
        }
        let defines_ret = f.blocks.iter().any(|b| {
            b.operations
                .iter()
                .any(|op| defined_register_iter(op).any(|r| r == ret_reg))
        });
        if !defines_ret {
            return None;
        }
        Some(ret_reg)
    } else {
        None
    };

    Some(CalleePlan {
        function: f.clone(),
        single_return,
    })
}

fn remap_op(op: &Op, map: &[Reg], block_offset: usize) -> Op {
    let m = |r: &Reg| map[r.0];
    let mv = |rs: &[Reg]| rs.iter().map(|r| map[r.0]).collect::<Vec<_>>();
    match op {
        Op::Const { dest, value } => Op::Const { dest: m(dest), value: value.clone() },
        Op::Array { dest, elements } => Op::Array { dest: m(dest), elements: mv(elements) },
        Op::Index { dest, source, index } => Op::Index { dest: m(dest), source: m(source), index: m(index) },
        Op::WithIndex { dest, source, index, value } => Op::WithIndex {
            dest: m(dest), source: m(source), index: m(index), value: m(value),
        },
        Op::Slice { dest, source, start, end } => Op::Slice {
            dest: m(dest), source: m(source), start: m(start), end: m(end),
        },
        Op::Len { dest, source } => Op::Len { dest: m(dest), source: m(source) },
        Op::TextConcat { dest, left, right } => Op::TextConcat { dest: m(dest), left: m(left), right: m(right) },
        Op::TextClone { dest, source } => Op::TextClone { dest: m(dest), source: m(source) },
        Op::TextSplice { dest, source, start, end, replacement } => Op::TextSplice {
            dest: m(dest), source: m(source), start: m(start), end: m(end), replacement: m(replacement),
        },
        Op::TextTruncate { dest, source, length } => Op::TextTruncate {
            dest: m(dest), source: m(source), length: m(length),
        },
        Op::TextQuery { dest, source, needle, query } => Op::TextQuery {
            dest: m(dest), source: m(source), needle: m(needle), query: *query,
        },
        Op::Clone { dest, source } => Op::Clone { dest: m(dest), source: m(source) },
        Op::MapNew { dest } => Op::MapNew { dest: m(dest) },
        Op::MapPut { dest, source, key, value } => Op::MapPut {
            dest: m(dest), source: m(source), key: m(key), value: m(value),
        },
        Op::MapGet { dest, source, key } => Op::MapGet { dest: m(dest), source: m(source), key: m(key) },
        Op::MapRemove { dest, updated, source, key } => Op::MapRemove {
            dest: m(dest), updated: m(updated), source: m(source), key: m(key),
        },
        Op::BinaryNew { dest } => Op::BinaryNew { dest: m(dest) },
        Op::BinaryPush { dest, source, value } => Op::BinaryPush {
            dest: m(dest), source: m(source), value: m(value),
        },
        Op::BinaryConcat { dest, left, right } => Op::BinaryConcat {
            dest: m(dest), left: m(left), right: m(right),
        },
        Op::VecNew { dest, capacity } => Op::VecNew { dest: m(dest), capacity: m(capacity) },
        Op::VecFrom { dest, source } => Op::VecFrom { dest: m(dest), source: m(source) },
        Op::VecPush { dest, source, value } => Op::VecPush {
            dest: m(dest), source: m(source), value: m(value),
        },
        Op::VecInsert { dest, source, index, value } => Op::VecInsert {
            dest: m(dest), source: m(source), index: m(index), value: m(value),
        },
        Op::VecReserve { dest, source, additional } => Op::VecReserve {
            dest: m(dest), source: m(source), additional: m(additional),
        },
        Op::VecClear { dest, source } => Op::VecClear { dest: m(dest), source: m(source) },
        Op::VecClone { dest, source } => Op::VecClone { dest: m(dest), source: m(source) },
        Op::VecExtend { dest, source, other } => Op::VecExtend {
            dest: m(dest), source: m(source), other: m(other),
        },
        Op::VecTruncate { dest, source, length } => Op::VecTruncate {
            dest: m(dest), source: m(source), length: m(length),
        },
        Op::VecReverse { dest, source } => Op::VecReverse { dest: m(dest), source: m(source) },
        Op::VecSwap { dest, source, left, right } => Op::VecSwap {
            dest: m(dest), source: m(source), left: m(left), right: m(right),
        },
        Op::VecPop { dest, updated, source } => Op::VecPop {
            dest: m(dest), updated: m(updated), source: m(source),
        },
        Op::VecRemove { dest, updated, source, index } => Op::VecRemove {
            dest: m(dest), updated: m(updated), source: m(source), index: m(index),
        },
        Op::Capacity { dest, source } => Op::Capacity { dest: m(dest), source: m(source) },
        Op::Record { dest, fields } => Op::Record { dest: m(dest), fields: mv(fields) },
        Op::Field { dest, source, index } => Op::Field {
            dest: m(dest), source: m(source), index: *index,
        },
        Op::WithField { dest, source, index, value } => Op::WithField {
            dest: m(dest), source: m(source), index: *index, value: m(value),
        },
        Op::Make { dest, variant, payload } => Op::Make {
            dest: m(dest), variant: *variant, payload: payload.map(|r| map[r.0]),
        },
        Op::Test { dest, source, variant } => Op::Test {
            dest: m(dest), source: m(source), variant: *variant,
        },
        Op::Extract { dest, source, variant } => Op::Extract {
            dest: m(dest), source: m(source), variant: *variant,
        },
        Op::Equal { dest, left, right } => Op::Equal {
            dest: m(dest), left: m(left), right: m(right),
        },
        Op::Binary { dest, op, left, right } => Op::Binary {
            dest: m(dest), op: *op, left: m(left), right: m(right),
        },
        Op::Unary { dest, op, value } => Op::Unary { dest: m(dest), op: *op, value: m(value) },
        Op::Call { dest, name, args } => Op::Call {
            dest: m(dest), name: name.clone(), args: mv(args),
        },
        Op::CallUnit { name, args } => Op::CallUnit { name: name.clone(), args: mv(args) },
        Op::Phi { dest, sources } => Op::Phi {
            dest: m(dest),
            sources: sources
                .iter()
                .map(|(b, r)| (Block(b.0 + block_offset), map[r.0]))
                .collect(),
        },
    }
}

fn allocate_reg_map(
    caller: &mut Function,
    callee: &Function,
    args: &[Reg],
    single_return: Option<(Reg, Reg)>,
) -> Vec<Reg> {
    let mut map = vec![Reg(usize::MAX); callee.kinds.len()];
    for (param, arg) in callee.parameters.iter().zip(args.iter()) {
        map[param.0] = *arg;
    }
    if let Some((ret_reg, dest)) = single_return {
        map[ret_reg.0] = dest;
    }
    for (idx, kind) in callee.kinds.iter().enumerate() {
        if map[idx].0 == usize::MAX {
            let fresh = Reg(caller.kinds.len());
            caller.kinds.push(kind.clone());
            map[idx] = fresh;
        }
    }
    map
}

fn rewrite_phi_predecessor(
    blocks: &mut [BasicBlock],
    old_pred: Block,
    new_pred: Block,
    skip_fault_target: Option<Block>,
) {
    for (idx, block) in blocks.iter_mut().enumerate() {
        if skip_fault_target == Some(Block(idx)) {
            continue;
        }
        for op in &mut block.operations {
            match op {
                Op::Phi { sources, .. } => {
                    for (pred, _) in sources.iter_mut() {
                        if *pred == old_pred {
                            *pred = new_pred;
                        }
                    }
                }
                _ => break,
            }
        }
    }
}

/// Inline small container helpers (single-block and small acyclic multi-block)
/// into callers across `functions`. Returns the number of call sites inlined.
pub fn inline_small_helpers(functions: &mut [Function]) -> usize {
    if !inline_enabled() || functions.len() <= 1 {
        return 0;
    }
    let mut total_inlined = 0usize;
    for _pass in 0..3 {
        let candidates: HashMap<String, CalleePlan> = functions
            .iter()
            .filter_map(|f| eligible_callee(f).map(|plan| (f.name.clone(), plan)))
            .collect();
        if candidates.is_empty() {
            break;
        }

        let mut pass_inlined = 0usize;
        for caller in functions.iter_mut() {
            if caller.recoverable {
                continue;
            }
            let caller_name = caller.name.clone();
            let mut block_idx = 0usize;
            while block_idx < caller.blocks.len() {
                let can_inline_any = caller.blocks[block_idx].operations.iter().any(|op| {
                    matches!(op, Op::Call { name, .. } if name != &caller_name && candidates.contains_key(name))
                });
                if !can_inline_any {
                    block_idx += 1;
                    continue;
                }

                let has_locs = caller.locations.len() == caller.blocks.len();
                let block_has_locs = has_locs
                    && caller.locations[block_idx].len()
                        == caller.blocks[block_idx].operations.len();
                let old_ops = std::mem::take(&mut caller.blocks[block_idx].operations);
                let old_locs = if block_has_locs {
                    std::mem::take(&mut caller.locations[block_idx])
                } else {
                    Vec::new()
                };
                let mut new_ops = Vec::with_capacity(old_ops.len());
                let mut new_locs = if block_has_locs {
                    Vec::with_capacity(old_locs.len())
                } else {
                    Vec::new()
                };

                let mut split_block = false;
                let mut ops_iter = old_ops.into_iter().enumerate();
                while let Some((op_idx, op)) = ops_iter.next() {
                    let loc = if block_has_locs { old_locs[op_idx] } else { None };
                    let Some((dest, plan, args_ok)) = (match &op {
                        Op::Call { dest, name, args } if name != &caller_name => {
                            candidates.get(name).map(|plan| {
                                let callee = &plan.function;
                                let result_ok = match plan.single_return {
                                    Some(ret_reg) => caller.kinds[dest.0] == callee.kinds[ret_reg.0],
                                    None => callee.signature.result.as_ref() == Some(&caller.kinds[dest.0]),
                                };
                                let ok = args.len() == callee.parameters.len()
                                    && args
                                        .iter()
                                        .zip(&callee.parameters)
                                        .all(|(a, p)| caller.kinds[a.0] == callee.kinds[p.0])
                                    && result_ok
                                    && caller.kinds.len() + callee.kinds.len() <= MAX_CALLER_REGS;
                                (*dest, plan, ok)
                            })
                        }
                        _ => None,
                    }) else {
                        new_ops.push(op);
                        if block_has_locs {
                            new_locs.push(loc);
                        }
                        continue;
                    };

                    if !args_ok {
                        new_ops.push(op);
                        if block_has_locs {
                            new_locs.push(loc);
                        }
                        continue;
                    }

                    let callee = &plan.function;
                    let Op::Call { args, .. } = &op else {
                        unreachable!()
                    };

                    if callee.blocks.len() == 1 {
                        let map = allocate_reg_map(
                            caller,
                            callee,
                            args,
                            plan.single_return.map(|r| (r, dest)),
                        );
                        for callee_op in &callee.blocks[0].operations {
                            new_ops.push(remap_op(callee_op, &map, 0));
                            if block_has_locs {
                                new_locs.push(loc);
                            }
                        }
                        pass_inlined += 1;
                        continue;
                    }

                    if caller.blocks.len() + callee.blocks.len() + 1 > MAX_CALLER_BLOCKS {
                        new_ops.push(op);
                        if block_has_locs {
                            new_locs.push(loc);
                        }
                        continue;
                    }

                    let map = allocate_reg_map(
                        caller,
                        callee,
                        args,
                        plan.single_return.map(|r| (r, dest)),
                    );
                    let cont_idx = caller.blocks.len();
                    let cont_block = Block(cont_idx);
                    let callee_base = cont_idx + 1;

                    let mut return_sources = Vec::new();
                    let mut callee_blocks = Vec::with_capacity(callee.blocks.len());
                    let mut callee_locs = if has_locs {
                        Vec::with_capacity(callee.blocks.len())
                    } else {
                        Vec::new()
                    };
                    for (b_idx, c_block) in callee.blocks.iter().enumerate() {
                        let ops: Vec<Op> = c_block
                            .operations
                            .iter()
                            .map(|c_op| remap_op(c_op, &map, callee_base))
                            .collect();
                        let exit = match c_block.exit.as_ref().expect("verified callee terminator") {
                            Exit::Jump(target) => Exit::Jump(Block(callee_base + target.0)),
                            Exit::Branch { condition, yes, no } => Exit::Branch {
                                condition: map[condition.0],
                                yes: Block(callee_base + yes.0),
                                no: Block(callee_base + no.0),
                            },
                            Exit::Trap => Exit::Trap,
                            Exit::Return(r) => {
                                return_sources.push((Block(callee_base + b_idx), map[r.0]));
                                Exit::Jump(cont_block)
                            }
                            Exit::ReturnUnit | Exit::ReturnCaptured { .. } => {
                                unreachable!("checked by eligible_callee")
                            }
                        };
                        if has_locs {
                            callee_locs.push(vec![loc; ops.len()]);
                        }
                        callee_blocks.push(BasicBlock {
                            operations: ops,
                            exit: Some(exit),
                            fault_target: caller.blocks[block_idx].fault_target,
                        });
                    }

                    let tail_ops: Vec<(usize, Op)> = ops_iter.collect();
                    let mut cont_ops = Vec::with_capacity(tail_ops.len() + 1);
                    let mut cont_locs = if block_has_locs {
                        Vec::with_capacity(tail_ops.len() + 1)
                    } else {
                        Vec::new()
                    };
                    if plan.single_return.is_none() {
                        cont_ops.push(Op::Phi {
                            dest,
                            sources: return_sources,
                        });
                        if block_has_locs {
                            cont_locs.push(None);
                        }
                    }
                    for (tail_idx, tail_op) in tail_ops {
                        cont_ops.push(tail_op);
                        if block_has_locs {
                            cont_locs.push(old_locs[tail_idx]);
                        }
                    }

                    caller.blocks[block_idx].operations = std::mem::take(&mut new_ops);
                    if block_has_locs {
                        caller.locations[block_idx] = std::mem::take(&mut new_locs);
                    }
                    let old_exit = caller.blocks[block_idx]
                        .exit
                        .replace(Exit::Jump(Block(callee_base)));

                    let caller_ft = caller.blocks[block_idx].fault_target;
                    rewrite_phi_predecessor(
                        &mut caller.blocks[..cont_idx],
                        Block(block_idx),
                        cont_block,
                        caller_ft,
                    );
                    if let Some(ft) = caller_ft {
                        let callee_len = callee_blocks.len();
                        for op in &mut caller.blocks[ft.0].operations {
                            let Op::Phi { sources, .. } = op else { break };
                            if let Some(&(_, src_reg)) =
                                sources.iter().find(|(p, _)| *p == Block(block_idx))
                            {
                                sources.push((cont_block, src_reg));
                                for ci in 0..callee_len {
                                    sources.push((Block(callee_base + ci), src_reg));
                                }
                            }
                        }
                    }

                    caller.blocks.push(BasicBlock {
                        operations: cont_ops,
                        exit: old_exit,
                        fault_target: caller_ft,
                    });
                    caller.blocks.extend(callee_blocks);
                    if has_locs {
                        caller.locations.push(cont_locs);
                        caller.locations.extend(callee_locs);
                    }

                    pass_inlined += 1;
                    split_block = true;
                    break;
                }

                if !split_block {
                    caller.blocks[block_idx].operations = std::mem::take(&mut new_ops);
                    if block_has_locs {
                        caller.locations[block_idx] = std::mem::take(&mut new_locs);
                    }
                }
                block_idx += 1;
            }
        }
        total_inlined += pass_inlined;
        if pass_inlined == 0 {
            break;
        }
    }
    total_inlined
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::nested;

    fn mangle_helper_and_inline(functions: &mut [Function], raw_name: &str, mangled: &str) {
        for f in functions.iter_mut() {
            if f.name == raw_name {
                f.name = mangled.into();
            }
            for b in &mut f.blocks {
                for op in &mut b.operations {
                    if let Op::Call { name, .. } = op {
                        if name == raw_name {
                            *name = mangled.into();
                        }
                    }
                }
            }
        }
        let count = inline_small_helpers(functions);
        assert!(
            count > 0,
            "did not inline {mangled}; functions={:?}",
            functions
                .iter()
                .map(|f| (
                    &f.name,
                    f.blocks.len(),
                    f.blocks.iter().map(|b| b.operations.len()).sum::<usize>(),
                    f.blocks.iter().map(|b| b.exit.clone()).collect::<Vec<_>>()
                ))
                .collect::<Vec<_>>()
        );
        let caller = functions.iter().find(|f| f.name == "caller").unwrap();
        assert!(!caller
            .blocks
            .iter()
            .flat_map(|b| &b.operations)
            .any(|op| matches!(op, Op::Call { name, .. } if name == mangled)));
        let mut sigs = nested::intrinsic_signatures();
        for f in functions.iter() {
            sigs.insert(f.name.clone(), f.signature.clone());
        }
        nested::verify(caller, &sigs).unwrap();
    }

    #[test]
    fn inlines_single_block_set_wrapper_and_passes_verifier() {
        let ast = celc_parser::parse(
            "struct SetWrap { entries: Map<u64, bool> }
             is_elem(elem: u64, s: SetWrap): bool ->
                 return map_has(s.entries, elem)
             .
             caller(s: SetWrap, n: u64): u64 ->
                 i: u64 = 0,
                 hits: u64 = 0,
                 while i < n {
                     if is_elem(i, clone(s)) -> begin hits += 1 end end,
                     i += 1
                 },
                 return hits
             .",
        )
        .unwrap();
        let mut functions = nested::lower(&ast).unwrap();
        mangle_helper_and_inline(&mut functions, "is_elem", "__cel_mod_3_std_4_sets__is_elem");
    }

    #[test]
    fn inlines_multi_block_single_return_pop_helper() {
        let ast = celc_parser::parse(
            "struct QueueWrap { incoming: Vec<u64>, outgoing: Vec<u64> }
             struct PopOut { q: QueueWrap, v: Option<u64> }
             pop(q: QueueWrap): PopOut ->
                 if len(q.outgoing) == 0 -> begin
                     q.outgoing = clone(q.incoming),
                     q.incoming = vec_new(),
                     vec_reverse(q.outgoing)
                 end end,
                 value = vec_pop(q.outgoing),
                 return PopOut { q: q, v: value }
             .
             caller(q: QueueWrap, n: u64): u64 ->
                 i: u64 = 0,
                 sum: u64 = 0,
                 while i < n {
                     out = pop(q),
                     q = out.q,
                     case out.v of Some(v) -> begin sum += v end; None -> begin end end,
                     i += 1
                 },
                 return sum
             .",
        )
        .unwrap();
        let mut functions = nested::lower(&ast).unwrap();
        mangle_helper_and_inline(&mut functions, "pop", "__cel_mod_3_std_5_queue__pop");
    }

    #[test]
    fn inlines_multi_block_multi_return_peek_helper() {
        let ast = celc_parser::parse(
            "struct QueueWrap { incoming: Vec<u64>, outgoing: Vec<u64> }
             peek(q: QueueWrap): Option<u64> ->
                 no = len(q.outgoing),
                 if no > 0 -> begin return Some(clone(q.outgoing[no - 1])) end end,
                 if len(q.incoming) > 0 -> begin return Some(clone(q.incoming[0])) end end,
                 return None
             .
             caller(q: QueueWrap, n: u64): u64 ->
                 i: u64 = 0,
                 sum: u64 = 0,
                 while i < n {
                     case peek(clone(q)) of Some(v) -> begin sum += v end; None -> begin end end,
                     i += 1
                 },
                 return sum
             .",
        )
        .unwrap();
        let mut functions = nested::lower(&ast).unwrap();
        mangle_helper_and_inline(&mut functions, "peek", "__cel_mod_3_std_5_queue__peek");
    }

    #[test]
    fn inlines_thin_stdlib_runtime_primitive_wrapper() {
        let ast = celc_parser::parse(
            "prim_recv(sock: u64, n: u64): Result<Binary, String> ->
                 if sock == n -> begin return Ok(<<>>) end end,
                 return Err(\"e\")
             .
             prim_mono(): u64 ->
                 return 42
             .
             recv_wrap(sock: u64, n: u64): Result<Binary, String> ->
                 return prim_recv(sock, n)
             .
             mono_wrap(): u64 ->
                 return prim_mono()
             .
             caller(sock: u64): u64 ->
                 t0 = mono_wrap(),
                 case recv_wrap(sock, 64) of
                     Ok(b) -> begin return len(b) + t0 end;
                     Err(_) -> begin return t0 end
                 end
             .",
        )
        .unwrap();
        let mut functions = nested::lower(&ast).unwrap();
        for f in &mut functions {
            if f.name == "prim_recv" {
                f.name = "std::net::tcp_read".to_string();
            } else if f.name == "prim_mono" {
                f.name = "std::time::monotonic_ns".to_string();
            }
            for b in &mut f.blocks {
                for op in &mut b.operations {
                    if let Op::Call { name, .. } = op {
                        if name == "prim_recv" {
                            *name = "std::net::tcp_read".to_string();
                        } else if name == "prim_mono" {
                            *name = "std::time::monotonic_ns".to_string();
                        }
                    }
                }
            }
        }
        mangle_helper_and_inline(&mut functions, "recv_wrap", "__cel_mod_3_std_3_tcp__recv");
        mangle_helper_and_inline(&mut functions, "mono_wrap", "__cel_mod_3_std_4_time__monotonic_ns");
    }
}
