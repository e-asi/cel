use std::collections::{HashMap, HashSet};
use celc_mir::nested::{operand_iter, Exit, Function, Op, Reg};
use celc_mir::vector_liveness::{Transfer, VectorPlan};

/// Incoming arena handles that must have independent storage on the selected edge.
pub(super) fn copy_edges(
    func: &Function,
    plan: &VectorPlan,
    resets: &HashMap<Reg, Reg>,
) -> HashMap<(usize, usize), HashSet<Reg>> {
    let mut copies = HashMap::new();
    for (target, block) in func.blocks.iter().enumerate() {
        let Some(Op::Phi { sources, .. }) = block.operations.first() else {
            continue;
        };
        for (from, _) in sources {
            let edge = plan.phi_edge(target, from.0).expect("verified Phi edge");
            for phi in &edge.assignments {
                let shape = &func.kinds[phi.dest.0];
                // Even in a callee, updates to copy values (e.g. a scalar array)
                // always build a new value: VectorPlan never moves their storage.
                if phi.source != phi.dest
                    && matches!(phi.transfer, Transfer::Copy)
                    && !shape.is_copy_value()
                    && super::needs_deep_clone(shape)
                {
                    copies
                        .entry((from.0, target))
                        .or_insert_with(HashSet::new)
                        .insert(phi.dest);
                }
            }
        }
    }
    if copies.is_empty() {
        return copies;
    }
    let observed = observed_values(func);
    copies.retain(|_, dests| {
        dests.retain(|r| observed[r.0]);
        !dests.is_empty()
    });
    if !copies.is_empty() {
        let may_write = reachable_write_or_escape(func, plan, resets);
        copies.retain(|&(_, target), _| may_write[target]);
    }
    copies
}

/// Any non-Phi read can distinguish the old contents. Follow Phi chains and
/// loop backedges from those reads. The implicit operand of a private Vec reset
/// only supplies exclusive storage to clear; its old contents are unobserved.
fn observed_values(func: &Function) -> Vec<bool> {
    let mut used = vec![false; func.kinds.len()];
    let mut inputs = vec![&[][..]; func.kinds.len()];
    for block in &func.blocks {
        for op in &block.operations {
            if let Op::Phi { dest, sources } = op {
                inputs[dest.0] = sources.as_slice();
            } else {
                for reg in operand_iter(op) {
                    used[reg.0] = true;
                }
            }
        }
        match &block.exit {
            Some(Exit::Return(reg)) => used[reg.0] = true,
            Some(Exit::ReturnCaptured { reply, values }) => {
                for reg in reply.iter().chain(values) {
                    used[reg.0] = true;
                }
            }
            _ => {}
        }
    }
    let mut pending: Vec<_> = (0..inputs.len())
        .filter(|&r| used[r] && !inputs[r].is_empty())
        .collect();
    while let Some(dest) = pending.pop() {
        for &(_, src) in inputs[dest] {
            if !used[src.0] {
                used[src.0] = true;
                pending.push(src.0);
            }
        }
    }
    used
}

/// Sharing is safe when the remainder of the function only reads the handles.
/// A write through *either* name is observable, including in a callee or after
/// returning an aggregate. Mark all predecessors of these operations.
fn reachable_write_or_escape(
    func: &Function,
    plan: &VectorPlan,
    resets: &HashMap<Reg, Reg>,
) -> Vec<bool> {
    let mut may_write = vec![false; func.blocks.len()];
    let mut predecessors = vec![Vec::new(); func.blocks.len()];
    let mut pending = Vec::new();
    for (index, block) in func.blocks.iter().enumerate() {
        let writes = block.operations.iter().enumerate().any(|(i, op)| {
            plan.moves_update_source(index, i)
                || matches!(op, Op::Call { .. } | Op::CallUnit { .. })
                || matches!(op, Op::VecNew { dest, .. } if resets.contains_key(dest))
        });
        if let Some(ft) = block.fault_target {
            predecessors[ft.0].push(index);
        }
        let escapes = match &block.exit {
            Some(Exit::Jump(to)) => {
                predecessors[to.0].push(index);
                false
            }
            Some(Exit::Branch { yes, no, .. }) => {
                predecessors[yes.0].push(index);
                predecessors[no.0].push(index);
                false
            }
            Some(Exit::Return(reg)) => !func.kinds[reg.0].is_copy_value(),
            Some(Exit::ReturnCaptured { .. }) => true,
            _ => false,
        };
        if writes || escapes {
            may_write[index] = true;
            pending.push(index);
        }
    }
    while let Some(block) = pending.pop() {
        for &pred in &predecessors[block] {
            if !may_write[pred] {
                may_write[pred] = true;
                pending.push(pred);
            }
        }
    }
    may_write
}
