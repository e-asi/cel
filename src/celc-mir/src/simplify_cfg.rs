//! CFG simplification for lowered Typed MIR:
//! - Folds `Equal(bool_reg, Const(Bool(true/false)))` feeding `Exit::Branch`.
//! - Propagates known boolean values down single-predecessor branch edges.
//! - Jump-threads constant-condition incoming edges through Phi-only branch blocks
//!   (e.g., short-circuit `&&` / `||` and pattern-match guard chains).
//! - Collapses empty unconditional jump forwarding blocks and prunes unreachable blocks.
//! - Eliminates duplicate constant-index `Op::Index` loads on immutable `Binary` values
//!   within single-predecessor dominator chains.

use std::collections::{HashMap, HashSet};

use crate::nested::{defined_register_iter, operand_iter, Block, Exit, Function, Op, Reg};
use crate::sum_layout::{Value, ValueShape};

pub fn simplify_functions(functions: &mut [Function]) {
    for func in functions.iter_mut() {
        simplify_function(func);
    }
}

pub fn simplify_function(func: &mut Function) {
    if simplify_function_inner(func) {
        compact_registers(func);
    }
}

pub(crate) fn prune_unreachable_and_compact(func: &mut Function) {
    prune_unreachable_blocks(func);
    compact_registers(func);
}

/// Simplifies CFGs (including functions with loops) for JIT lowering while preserving
/// `func.kinds` (logical frame-size metering) and loop-header structure (safepoints/backedges).
pub fn simplify_acyclic_for_jit(func: &mut Function) -> bool {
    simplify_function_inner(func)
}

fn find_loop_headers(func: &Function) -> Vec<bool> {
    let n = func.blocks.len();
    let mut headers = vec![false; n];
    if n == 0 {
        return headers;
    }
    // 0 = unvisited, 1 = on stack, 2 = done
    let mut state = vec![0u8; n];
    let mut stack: Vec<(usize, u8)> = vec![(0, 0)];
    state[0] = 1;
    while let Some((b, phase)) = stack.pop() {
        let next_target = match (phase, &func.blocks[b].exit) {
            (0, Some(Exit::Jump(t))) => {
                stack.push((b, 2));
                Some(t.0)
            }
            (0, Some(Exit::Branch { yes, .. })) => {
                stack.push((b, 1));
                Some(yes.0)
            }
            (1, Some(Exit::Branch { no, .. })) => {
                stack.push((b, 2));
                Some(no.0)
            }
            _ => {
                state[b] = 2;
                None
            }
        };
        if let Some(t) = next_target {
            if state[t] == 1 {
                headers[t] = true;
            } else if state[t] == 0 {
                state[t] = 1;
                stack.push((t, 0));
            }
        }
    }
    headers
}

fn simplify_function_inner(func: &mut Function) -> bool {
    if func.blocks.is_empty() || func.blocks.iter().any(|b| b.exit.is_none()) {
        return false;
    }
    if func.blocks.len() < 3 {
        let pruned = prune_dead_pure_ops(func);
        let cse_changed = cse_immutable_binary_const_index(func);
        return pruned || cse_changed;
    }

    let mut ever_changed = false;
    for _ in 0..24 {
        let mut changed = false;
        changed |= fold_branch_bool_equals(func);
        changed |= simplify_trivial_phis(func);
        changed |= fold_const_branches(func);
        changed |= propagate_branch_booleans(func);
        if changed {
            let _ = prune_dead_pure_ops(func);
        }
        changed |= thread_bool_phi_branches(func);
        changed |= collapse_empty_jumps(func);
        if changed {
            ever_changed = true;
            prune_unreachable_blocks(func);
        } else {
            break;
        }
    }

    if ever_changed {
        simplify_trivial_phis(func);
    }
    let pruned = prune_dead_pure_ops(func);
    let cse_changed = cse_immutable_binary_const_index(func);
    ever_changed || pruned || cse_changed
}

fn collect_const_bools(func: &Function) -> Vec<Option<bool>> {
    let mut out = vec![None; func.kinds.len()];
    for b in &func.blocks {
        for op in &b.operations {
            if let Op::Const { dest, value: Value::Bool(v) } = op {
                out[dest.0] = Some(*v);
            }
        }
    }
    out
}

fn compute_preds(func: &Function) -> Vec<Vec<usize>> {
    let mut preds = vec![Vec::new(); func.blocks.len()];
    for (bi, b) in func.blocks.iter().enumerate() {
        match b.exit {
            Some(Exit::Jump(t)) => {
                if !preds[t.0].contains(&bi) {
                    preds[t.0].push(bi);
                }
            }
            Some(Exit::Branch { yes, no, .. }) => {
                if !preds[yes.0].contains(&bi) {
                    preds[yes.0].push(bi);
                }
                if !preds[no.0].contains(&bi) {
                    preds[no.0].push(bi);
                }
            }
            _ => {}
        }
        if let Some(ft) = b.fault_target {
            if !preds[ft.0].contains(&bi) {
                preds[ft.0].push(bi);
            }
        }
    }
    preds
}

fn replace_reg_in_op(op: &mut Op, old: Reg, new: Reg) {
    let r = |reg: &mut Reg| {
        if *reg == old {
            *reg = new;
        }
    };
    match op {
        Op::Const { .. } | Op::MapNew { .. } | Op::BinaryNew { .. } => {}
        Op::Array { elements, .. } | Op::Record { fields: elements, .. } => {
            for e in elements { r(e); }
        }
        Op::Index { source, index, .. } => { r(source); r(index); }
        Op::WithIndex { source, index, value, .. } => { r(source); r(index); r(value); }
        Op::Slice { source, start, end, .. } => { r(source); r(start); r(end); }
        Op::Len { source, .. }
        | Op::TextClone { source, .. }
        | Op::Clone { source, .. }
        | Op::VecFrom { source, .. }
        | Op::VecClear { source, .. }
        | Op::VecClone { source, .. }
        | Op::VecReverse { source, .. }
        | Op::VecPop { source, .. }
        | Op::Capacity { source, .. }
        | Op::Field { source, .. }
        | Op::Test { source, .. }
        | Op::Extract { source, .. } => r(source),
        Op::TextConcat { left, right, .. }
        | Op::BinaryConcat { left, right, .. }
        | Op::Equal { left, right, .. }
        | Op::Binary { left, right, .. } => { r(left); r(right); }
        Op::TextSplice { source, start, end, replacement, .. } => {
            r(source); r(start); r(end); r(replacement);
        }
        Op::TextTruncate { source, length, .. } | Op::VecTruncate { source, length, .. } => {
            r(source); r(length);
        }
        Op::TextQuery { source, needle, .. } => { r(source); r(needle); }
        Op::MapPut { source, key, value, .. } => { r(source); r(key); r(value); }
        Op::MapGet { source, key, .. } | Op::MapRemove { source, key, .. } => {
            r(source); r(key);
        }
        Op::BinaryPush { source, value, .. }
        | Op::VecPush { source, value, .. }
        | Op::WithField { source, value, .. } => { r(source); r(value); }
        Op::VecNew { capacity, .. } => r(capacity),
        Op::VecInsert { source, index, value, .. } => { r(source); r(index); r(value); }
        Op::VecReserve { source, additional, .. } => { r(source); r(additional); }
        Op::VecExtend { source, other, .. } => { r(source); r(other); }
        Op::VecSwap { source, left, right, .. } => { r(source); r(left); r(right); }
        Op::VecRemove { source, index, .. } => { r(source); r(index); }
        Op::Make { payload, .. } => {
            if let Some(p) = payload { r(p); }
        }
        Op::Unary { value, .. } => r(value),
        Op::Call { args, .. } | Op::CallUnit { args, .. } => {
            for a in args { r(a); }
        }
        Op::Phi { sources, .. } => {
            for (_, src) in sources { r(src); }
        }
    }
}

fn replace_reg_uses(func: &mut Function, old: Reg, new: Reg) {
    if old == new {
        return;
    }
    for b in &mut func.blocks {
        for op in &mut b.operations {
            replace_reg_in_op(op, old, new);
        }
        match &mut b.exit {
            Some(Exit::Branch { condition, .. }) if *condition == old => *condition = new,
            Some(Exit::Return(r)) if *r == old => *r = new,
            Some(Exit::ReturnCaptured { reply, values }) => {
                if let Some(r) = reply {
                    if *r == old { *r = new; }
                }
                for v in values {
                    if *v == old { *v = new; }
                }
            }
            _ => {}
        }
    }
}

fn remove_phi_pred(func: &mut Function, target: usize, pred: usize) {
    for op in &mut func.blocks[target].operations {
        if let Op::Phi { sources, .. } = op {
            sources.retain(|(b, _)| b.0 != pred);
        }
    }
}

fn fold_branch_bool_equals(func: &mut Function) -> bool {
    let mut def_counts = vec![0u32; func.kinds.len()];
    for &p in &func.parameters {
        if let Some(c) = def_counts.get_mut(p.0) {
            *c = c.saturating_add(1);
        }
    }
    for b in &func.blocks {
        for op in &b.operations {
            for r in defined_register_iter(op) {
                if let Some(c) = def_counts.get_mut(r.0) {
                    *c = c.saturating_add(1);
                }
            }
        }
    }
    let const_bool = collect_const_bools(func);
    let mut eq_defs: HashMap<Reg, (Reg, Reg)> = HashMap::new();
    let mut not_defs: HashMap<Reg, Reg> = HashMap::new();
    for b in &func.blocks {
        for op in &b.operations {
            match op {
                Op::Equal { dest, left, right }
                    if def_counts.get(dest.0) == Some(&1)
                        && def_counts.get(left.0) == Some(&1)
                        && def_counts.get(right.0) == Some(&1) =>
                {
                    eq_defs.insert(*dest, (*left, *right));
                }
                Op::Unary { dest, op: crate::nested::Unary::Not, value }
                    if def_counts.get(dest.0) == Some(&1)
                        && def_counts.get(value.0) == Some(&1) =>
                {
                    not_defs.insert(*dest, *value);
                }
                _ => {}
            }
        }
    }
    let mut changed = false;
    for b in &mut func.blocks {
        if let Some(Exit::Branch { mut condition, mut yes, mut no }) = b.exit {
            if yes == no {
                b.exit = Some(Exit::Jump(yes));
                changed = true;
                continue;
            }
            let mut local_changed = false;
            for _ in 0..8 {
                if let Some(&inner) = not_defs.get(&condition) {
                    condition = inner;
                    std::mem::swap(&mut yes, &mut no);
                    local_changed = true;
                    continue;
                }
                if let Some(&(left, right)) = eq_defs.get(&condition) {
                    if func.kinds[left.0] == ValueShape::Bool {
                        if let Some(cv) = const_bool[right.0] {
                            condition = left;
                            if !cv {
                                std::mem::swap(&mut yes, &mut no);
                            }
                            local_changed = true;
                            continue;
                        }
                    }
                    if func.kinds[right.0] == ValueShape::Bool {
                        if let Some(cv) = const_bool[left.0] {
                            condition = right;
                            if !cv {
                                std::mem::swap(&mut yes, &mut no);
                            }
                            local_changed = true;
                            continue;
                        }
                    }
                }
                break;
            }
            if local_changed {
                b.exit = Some(Exit::Branch { condition, yes, no });
                changed = true;
            }
        }
    }
    changed
}

fn simplify_trivial_phis(func: &mut Function) -> bool {
    // A trivial Phi can forward another Phi removed in the same pass. Map
    // each removed destination to its surviving definition before rewriting
    // uses. The order of blocks need not be the definition order.
    fn representative(aliases: &mut [Reg], mut reg: Reg) -> Reg {
        while aliases[reg.0] != reg {
            let parent = aliases[reg.0];
            aliases[reg.0] = aliases[parent.0];
            reg = aliases[reg.0];
        }
        reg
    }

    let mut aliases = Vec::new();
    for b in &mut func.blocks {
        b.operations.retain(|op| {
            let Op::Phi { dest, sources } = op else { return true; };
            let mut unique: Option<Reg> = None;
            for &(_, src) in sources {
                if src == *dest {
                    continue;
                }
                match unique {
                    None => unique = Some(src),
                    Some(prev) if prev == src => {}
                    Some(_) => return true,
                }
            }
            if let Some(u) = unique {
                if aliases.is_empty() {
                    aliases = (0..func.kinds.len()).map(Reg).collect();
                }
                let source = representative(&mut aliases, u);
                if source != *dest {
                    aliases[dest.0] = source;
                    return false;
                }
            }
            true
        });
    }
    if aliases.is_empty() {
        return false;
    }
    for index in 0..aliases.len() {
        aliases[index] = representative(&mut aliases, Reg(index));
    }
    remap_registers(func, &aliases);
    true
}

fn fold_const_branches(func: &mut Function) -> bool {
    let const_bool = collect_const_bools(func);
    let mut changed = false;
    let mut to_remove_phi: Vec<(usize, usize)> = Vec::new();
    for (bi, b) in func.blocks.iter_mut().enumerate() {
        if let Some(Exit::Branch { condition, yes, no }) = b.exit {
            if let Some(cv) = const_bool[condition.0] {
                let (taken, untaken) = if cv { (yes, no) } else { (no, yes) };
                b.exit = Some(Exit::Jump(taken));
                if taken != untaken {
                    to_remove_phi.push((untaken.0, bi));
                }
                changed = true;
            }
        }
    }
    for (target, pred) in to_remove_phi {
        remove_phi_pred(func, target, pred);
    }
    changed
}

/// Compact O(N) representation of single-predecessor boolean branch facts
/// without per-block HashMap cloning.
struct SinglePredBoolFacts {
    edge_fact: Vec<Option<(Reg, bool)>>,
    /// Nearest strict ancestor in the single-pred tree that carries an `edge_fact`.
    fact_parent: Vec<Option<usize>>,
}

impl SinglePredBoolFacts {
    fn build(func: &Function, preds: &[Vec<usize>]) -> Self {
        let n = func.blocks.len();
        let mut children = vec![Vec::new(); n];
        let mut edge_fact: Vec<Option<(Reg, bool)>> = vec![None; n];
        let mut roots = Vec::new();
        for b in 0..n {
            if b == 0 || preds[b].len() != 1 {
                roots.push(b);
                continue;
            }
            let p = preds[b][0];
            children[p].push(b);
            if let Some(Exit::Branch { condition, yes, no }) = func.blocks[p].exit {
                if yes != no {
                    if yes.0 == b {
                        edge_fact[b] = Some((condition, true));
                    } else if no.0 == b {
                        edge_fact[b] = Some((condition, false));
                    }
                }
            }
        }
        let mut fact_parent: Vec<Option<usize>> = vec![None; n];
        let mut stack: Vec<(usize, Option<usize>)> = roots.into_iter().map(|r| (r, None)).collect();
        while let Some((b, nearest)) = stack.pop() {
            fact_parent[b] = nearest;
            let next_nearest = if edge_fact[b].is_some() { Some(b) } else { nearest };
            for &ch in &children[b] {
                stack.push((ch, next_nearest));
            }
        }
        Self { edge_fact, fact_parent }
    }

    fn get(&self, block: usize, reg: Reg) -> Option<bool> {
        let mut cur = Some(block);
        while let Some(b) = cur {
            if let Some((r, v)) = self.edge_fact[b] {
                if r == reg {
                    return Some(v);
                }
            }
            cur = self.fact_parent[b];
        }
        None
    }
}

fn propagate_branch_booleans(func: &mut Function) -> bool {
    let n = func.blocks.len();
    let preds = compute_preds(func);
    let mut children = vec![Vec::new(); n];
    let mut edge_fact: Vec<Option<(Reg, bool)>> = vec![None; n];
    let mut roots = Vec::new();

    for b in 0..n {
        if b == 0 || preds[b].len() != 1 {
            roots.push(b);
            continue;
        }
        let p = preds[b][0];
        children[p].push(b);
        if let Some(Exit::Branch { condition, yes, no }) = func.blocks[p].exit {
            if yes != no {
                if yes.0 == b {
                    edge_fact[b] = Some((condition, true));
                } else if no.0 == b {
                    edge_fact[b] = Some((condition, false));
                }
            }
        }
    }

    enum DfsStep {
        Enter(usize),
        Exit(Reg, Option<bool>),
    }

    let mut changed = false;
    let mut branch_rewrites: Vec<(usize, Block, Block)> = Vec::new();
    let mut to_remove_phi: Vec<(usize, usize)> = Vec::new();
    let mut phi_const_updates: Vec<(usize, usize, usize, bool)> = Vec::new(); // (target, op_idx, pred, val)

    // Scoped DFS with a single HashMap and undo stack avoids O(N^2) map cloning
    // along deep single-predecessor branch chains.
    let mut known: HashMap<Reg, bool> = HashMap::new();
    let mut stack: Vec<DfsStep> = roots.into_iter().map(DfsStep::Enter).collect();
    while let Some(step) = stack.pop() {
        match step {
            DfsStep::Exit(reg, prev) => {
                if let Some(old) = prev {
                    known.insert(reg, old);
                } else {
                    known.remove(&reg);
                }
            }
            DfsStep::Enter(bi) => {
                if let Some((reg, val)) = edge_fact[bi] {
                    let prev = known.insert(reg, val);
                    stack.push(DfsStep::Exit(reg, prev));
                }
                if !known.is_empty() {
                    let mut folded_branch = false;
                    if let Some(Exit::Branch { condition, yes, no }) = func.blocks[bi].exit {
                        if let Some(&val) = known.get(&condition) {
                            let (taken, untaken) = if val { (yes, no) } else { (no, yes) };
                            branch_rewrites.push((bi, taken, untaken));
                            folded_branch = true;
                        }
                    }
                    if !folded_branch {
                        // If this block jumps to a successor with a Phi that reads a known-constant bool from `bi`,
                        // materialize a Const(Bool(val)) in `bi` and substitute it in the Phi source.
                        if let Some(Exit::Jump(t)) = func.blocks[bi].exit {
                            for (oi, op) in func.blocks[t.0].operations.iter().enumerate() {
                                if let Op::Phi { sources, .. } = op {
                                    for &(pred, src) in sources {
                                        if pred.0 == bi {
                                            if let Some(&val) = known.get(&src) {
                                                phi_const_updates.push((t.0, oi, bi, val));
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                for &ch in &children[bi] {
                    stack.push(DfsStep::Enter(ch));
                }
            }
        }
    }

    for (bi, taken, untaken) in branch_rewrites {
        func.blocks[bi].exit = Some(Exit::Jump(taken));
        if taken != untaken {
            to_remove_phi.push((untaken.0, bi));
        }
        changed = true;
    }

    for (target, pred) in to_remove_phi {
        remove_phi_pred(func, target, pred);
    }

    if !phi_const_updates.is_empty() {
        let mut const_regs: HashMap<(usize, bool), Reg> = HashMap::new();
        for (target, oi, pred, val) in phi_const_updates {
            let creg = *const_regs.entry((pred, val)).or_insert_with(|| {
                let r = Reg(func.kinds.len());
                func.kinds.push(ValueShape::Bool);
                func.blocks[pred].operations.push(Op::Const {
                    dest: r,
                    value: Value::Bool(val),
                });
                r
            });
            if let Op::Phi { sources, .. } = &mut func.blocks[target].operations[oi] {
                for (p, s) in sources.iter_mut() {
                    if p.0 == pred && *s != creg {
                        *s = creg;
                        changed = true;
                    }
                }
            }
        }
    }

    changed
}

fn reachable_from(func: &Function, start: usize) -> HashSet<usize> {
    let mut visited = HashSet::new();
    let mut stack = vec![start];
    while let Some(b) = stack.pop() {
        if !visited.insert(b) {
            continue;
        }
        match func.blocks[b].exit {
            Some(Exit::Jump(t)) => stack.push(t.0),
            Some(Exit::Branch { yes, no, .. }) => {
                stack.push(yes.0);
                stack.push(no.0);
            }
            _ => {}
        }
        if let Some(ft) = func.blocks[b].fault_target {
            stack.push(ft.0);
        }
    }
    visited
}

fn reg_used_in_blocks(func: &Function, reg: Reg, blocks: &HashSet<usize>) -> bool {
    for &bi in blocks {
        let b = &func.blocks[bi];
        for op in &b.operations {
            if operand_iter(op).any(|r| r == reg) {
                return true;
            }
        }
        match &b.exit {
            Some(Exit::Branch { condition, .. }) if *condition == reg => return true,
            Some(Exit::Return(r)) if *r == reg => return true,
            Some(Exit::ReturnCaptured { reply, values })
                if (reply.is_some_and(|r| r == reg) || values.contains(&reg)) => {
                    return true;
                }
            _ => {}
        }
    }
    false
}

/// Threads constant-condition incoming edges `P -> M` directly to `M`'s taken successor `T`
/// when `M` is a Phi-only (or dead-Const/Equal + Phi) branch block and `T` has no Phis.
fn thread_bool_phi_branches(func: &mut Function) -> bool {
    let const_bool = collect_const_bools(func);
    let preds = compute_preds(func);
    let known = SinglePredBoolFacts::build(func, &preds);

    // Count uses of each reg outside its defining block.
    let mut reg_def_block: Vec<Option<usize>> = vec![None; func.kinds.len()];
    for (bi, b) in func.blocks.iter().enumerate() {
        for op in &b.operations {
            for r in defined_register_iter(op) {
                reg_def_block[r.0] = Some(bi);
            }
        }
    }
    let mut used_outside_def: Vec<bool> = vec![false; func.kinds.len()];
    for (bi, b) in func.blocks.iter().enumerate() {
        for op in &b.operations {
            for r in operand_iter(op) {
                if reg_def_block[r.0] != Some(bi) {
                    used_outside_def[r.0] = true;
                }
            }
        }
        match &b.exit {
            Some(Exit::Branch { condition, .. }) => {
                if reg_def_block[condition.0] != Some(bi) {
                    used_outside_def[condition.0] = true;
                }
            }
            Some(Exit::Return(r)) => {
                if reg_def_block[r.0] != Some(bi) {
                    used_outside_def[r.0] = true;
                }
            }
            Some(Exit::ReturnCaptured { reply, values }) => {
                for r in reply.iter().chain(values.iter()) {
                    if reg_def_block[r.0] != Some(bi) {
                        used_outside_def[r.0] = true;
                    }
                }
            }
            _ => {}
        }
    }

    let loop_headers = find_loop_headers(func);
    let mut changed = false;
    let mut touched_blocks = HashSet::new();
    for m in (1..func.blocks.len()).rev() {
        if touched_blocks.contains(&m) || loop_headers[m] {
            continue;
        }
        let Some(Exit::Branch { condition, yes, no }) = func.blocks[m].exit else {
            continue;
        };
        if yes.0 == m || no.0 == m || yes == no {
            continue;
        }
        // Only thread through blocks whose operations are strictly Phis and/or
        // dead pure Const/Equal ops (no side effects or live non-Phi defs).
        let mut phi_dests: Vec<Reg> = Vec::new();
        let mut cond_phi_sources: Option<Vec<(Block, Reg)>> = None;
        let mut eligible = true;
        for op in &func.blocks[m].operations {
            match op {
                Op::Phi { dest, sources } => {
                    phi_dests.push(*dest);
                    if *dest == condition {
                        cond_phi_sources = Some(sources.clone());
                    }
                }
                Op::Const { dest, .. } | Op::Equal { dest, .. } => {
                    if used_outside_def[dest.0] {
                        eligible = false;
                        break;
                    }
                }
                _ => {
                    eligible = false;
                    break;
                }
            }
        }
        if !eligible || preds[m].len() < 2 {
            continue;
        }

        let mut reach_cache: [Option<HashSet<usize>>; 2] = [None, None];
        for &p in &preds[m] {
            if p == m || touched_blocks.contains(&p) || func.blocks[p].fault_target == Some(Block(m)) {
                continue;
            }
            // Determine if `condition` is known constant on edge `p -> m`.
            let edge_val = if let Some(ref sources) = cond_phi_sources {
                sources
                    .iter()
                    .find(|(pb, _)| pb.0 == p)
                    .and_then(|(_, src)| const_bool[src.0].or_else(|| known.get(p, *src)))
            } else {
                const_bool[condition.0].or_else(|| known.get(p, condition))
            };
            let Some(val) = edge_val else { continue; };
            let target = if val { yes } else { no };

            // Target must have no Phis so redirecting `p -> target` requires no Phi patching.
            if func.blocks[target.0]
                .operations
                .iter()
                .any(|op| matches!(op, Op::Phi { .. }))
            {
                continue;
            }

            // Ensure no Phi defined in `m` is used anywhere reachable from `target`.
            let needs_reach_check = phi_dests.iter().any(|d| used_outside_def[d.0]);
            if needs_reach_check {
                let slot = usize::from(val);
                let reach = reach_cache[slot].get_or_insert_with(|| reachable_from(func, target.0));
                if reach.contains(&m)
                    || phi_dests
                        .iter()
                        .any(|&d| used_outside_def[d.0] && reg_used_in_blocks(func, d, reach))
                {
                    continue;
                }
            }

            // Redirect edge `p -> m` to `p -> target`.
            let mut redirected = false;
            match &mut func.blocks[p].exit {
                Some(Exit::Jump(t)) if t.0 == m => {
                    *t = target;
                    redirected = true;
                }
                Some(Exit::Branch { yes: py, no: pn, .. }) => {
                    if py.0 == m {
                        *py = target;
                        redirected = true;
                    }
                    if pn.0 == m {
                        *pn = target;
                        redirected = true;
                    }
                }
                _ => {}
            }
            if redirected {
                remove_phi_pred(func, m, p);
                touched_blocks.insert(p);
                touched_blocks.insert(m);
                touched_blocks.insert(target.0);
                changed = true;
            }
        }
    }

    changed
}

fn collapse_empty_jumps(func: &mut Function) -> bool {
    let loop_headers = find_loop_headers(func);
    let mut changed = false;
    for m in 1..func.blocks.len() {
        if loop_headers[m]
            || !func.blocks[m].operations.is_empty()
            || func.blocks[m].fault_target.is_some()
            || func.blocks.iter().any(|b| b.fault_target == Some(Block(m)))
        {
            continue;
        }
        let Some(Exit::Jump(target)) = func.blocks[m].exit else {
            continue;
        };
        if target.0 == m {
            continue;
        }
        // Only bypass `m` if `target` has no Phis (otherwise predecessor identity matters).
        if func.blocks[target.0]
            .operations
            .iter()
            .any(|op| matches!(op, Op::Phi { .. }))
        {
            continue;
        }
        for p in 0..func.blocks.len() {
            if p == m {
                continue;
            }
            match &mut func.blocks[p].exit {
                Some(Exit::Jump(t)) if t.0 == m => {
                    *t = target;
                    changed = true;
                }
                Some(Exit::Branch { yes, no, .. }) => {
                    if yes.0 == m {
                        *yes = target;
                        changed = true;
                    }
                    if no.0 == m {
                        *no = target;
                        changed = true;
                    }
                }
                _ => {}
            }
        }
    }
    changed
}

fn prune_unreachable_blocks(func: &mut Function) {
    let reach = reachable_from(func, 0);
    let old_len = func.blocks.len();
    if reach.len() == old_len {
        return;
    }
    let has_aligned_locs = func.locations.len() == old_len;
    let mut old_locs = if has_aligned_locs {
        std::mem::take(&mut func.locations).into_iter().map(Some).collect::<Vec<_>>()
    } else {
        Vec::new()
    };
    let mut old_to_new: Vec<Option<usize>> = vec![None; old_len];
    let mut new_blocks = Vec::with_capacity(reach.len());
    let mut new_locs = Vec::with_capacity(if has_aligned_locs { reach.len() } else { 0 });
    for (old_idx, block) in func.blocks.drain(..).enumerate() {
        if reach.contains(&old_idx) {
            let new_idx = new_blocks.len();
            old_to_new[old_idx] = Some(new_idx);
            new_blocks.push(block);
            if has_aligned_locs {
                new_locs.push(old_locs[old_idx].take().unwrap_or_default());
            }
        }
    }
    if has_aligned_locs {
        func.locations = new_locs;
    }
    for b in &mut new_blocks {
        for op in &mut b.operations {
            if let Op::Phi { sources, .. } = op {
                sources.retain_mut(|(pred, _)| {
                    if let Some(ni) = old_to_new[pred.0] {
                        *pred = Block(ni);
                        true
                    } else {
                        false
                    }
                });
            }
        }
        match &mut b.exit {
            Some(Exit::Jump(t)) => {
                *t = Block(old_to_new[t.0].expect("reachable jump target"));
            }
            Some(Exit::Branch { yes, no, .. }) => {
                *yes = Block(old_to_new[yes.0].expect("reachable branch yes"));
                *no = Block(old_to_new[no.0].expect("reachable branch no"));
            }
            _ => {}
        }
        if let Some(ft) = &mut b.fault_target {
            *ft = Block(old_to_new[ft.0].expect("reachable fault target"));
        }
    }
    func.blocks = new_blocks;
}

fn prune_dead_pure_ops(func: &mut Function) -> bool {
    let mut any_removed = false;
    for _ in 0..8 {
        let mut used = vec![false; func.kinds.len()];
        for b in &func.blocks {
            for op in &b.operations {
                for r in operand_iter(op) {
                    used[r.0] = true;
                }
            }
            match &b.exit {
                Some(Exit::Branch { condition, .. }) => used[condition.0] = true,
                Some(Exit::Return(r)) => used[r.0] = true,
                Some(Exit::ReturnCaptured { reply, values }) => {
                    for r in reply.iter().chain(values.iter()) {
                        used[r.0] = true;
                    }
                }
                _ => {}
            }
        }
        let mut removed = false;
        for b in &mut func.blocks {
            let before = b.operations.len();
            b.operations.retain(|op| match op {
                Op::Const { dest, .. }
                | Op::Equal { dest, .. }
                | Op::Phi { dest, .. }
                | Op::Array { dest, .. }
                | Op::Record { dest, .. }
                | Op::Field { dest, .. }
                | Op::WithField { dest, .. }
                | Op::Make { dest, .. }
                | Op::Test { dest, .. }
                | Op::Len { dest, .. }
                | Op::Capacity { dest, .. }

                | Op::Unary {
                    dest,
                    op:
                        crate::nested::Unary::Not
                        | crate::nested::Unary::BitNot
                        | crate::nested::Unary::IntCast
                        | crate::nested::Unary::ToU64Bits,
                    ..
                }
                | Op::Binary {
                    dest,
                    op:
                        crate::nested::Binary::NotEqual
                        | crate::nested::Binary::Less
                        | crate::nested::Binary::LessEqual
                        | crate::nested::Binary::Greater
                        | crate::nested::Binary::GreaterEqual
                        | crate::nested::Binary::Bits(
                            celc_parser::bitwise::Bitwise::And
                                | celc_parser::bitwise::Bitwise::Or
                                | celc_parser::bitwise::Bitwise::Xor,
                        ),
                    ..
                } if !func.kinds[dest.0].contains_heap()
                    && operand_iter(op).all(|r| !func.kinds[r.0].contains_heap()) =>
                {
                    used[dest.0]
                }
                _ => true,
            });
            if b.operations.len() != before {
                removed = true;
                any_removed = true;
            }
        }
        if !removed {
            break;
        }
    }
    any_removed
}

/// Eliminates duplicate `Op::Index { source, index }` on immutable `Binary` values
/// with the same constant index along single-predecessor dominator chains.
fn cse_immutable_binary_const_index(func: &mut Function) -> bool {
    let mut const_u64: Vec<Option<u64>> = vec![None; func.kinds.len()];
    let mut has_binary_index = false;
    for b in &func.blocks {
        for op in &b.operations {
            match op {
                Op::Const { dest, value: Value::U64(v) } => const_u64[dest.0] = Some(*v),
                Op::Const { dest, value: Value::I64(v) } if *v >= 0 => {
                    const_u64[dest.0] = Some(*v as u64);
                }
                Op::Index { source, .. } if func.kinds[source.0] == ValueShape::Binary => {
                    has_binary_index = true;
                }
                _ => {}
            }
        }
    }
    if !has_binary_index {
        return false;
    }

    let n = func.blocks.len();
    let preds = compute_preds(func);
    let mut children = vec![Vec::new(); n];
    let mut roots = Vec::new();
    for b in 0..n {
        if b == 0 || preds[b].len() != 1 {
            roots.push(b);
        } else {
            children[preds[b][0]].push(b);
        }
    }

    let mut replacements: Vec<(Reg, Reg)> = Vec::new();
    let mut to_remove: HashSet<(usize, usize)> = HashSet::new();
    type IndexCseStackEntry = (usize, HashMap<(Reg, u64), Reg>);
    let mut stack: Vec<IndexCseStackEntry> =
        roots.into_iter().map(|r| (r, HashMap::new())).collect();

    while let Some((bi, mut seen)) = stack.pop() {
        for (oi, op) in func.blocks[bi].operations.iter().enumerate() {
            if let Op::Index { dest, source, index } = op {
                if func.kinds[source.0] == ValueShape::Binary {
                    if let Some(k) = const_u64[index.0] {
                        if let Some(&prev) = seen.get(&(*source, k)) {
                            replacements.push((*dest, prev));
                            to_remove.insert((bi, oi));
                        } else {
                            seen.insert((*source, k), *dest);
                        }
                    }
                }
            }
        }
        for &ch in &children[bi] {
            stack.push((ch, seen.clone()));
        }
    }

    if replacements.is_empty() {
        return false;
    }
    for (bi, b) in func.blocks.iter_mut().enumerate() {
        let mut oi = 0usize;
        b.operations.retain(|_| {
            let keep = !to_remove.contains(&(bi, oi));
            oi += 1;
            keep
        });
    }
    let mut map: Vec<Reg> = (0..func.kinds.len()).map(Reg).collect();
    for (old, new) in replacements {
        let mut root = new;
        while map[root.0] != root {
            root = map[root.0];
        }
        map[old.0] = root;
    }
    for i in 0..map.len() {
        let mut root = map[i];
        while map[root.0] != root {
            root = map[root.0];
        }
        map[i] = root;
    }
    for b in &mut func.blocks {
        for op in &mut b.operations {
            remap_reg_in_op(op, &map);
        }
        match &mut b.exit {
            Some(Exit::Branch { condition, .. }) => *condition = map[condition.0],
            Some(Exit::Return(r)) => *r = map[r.0],
            Some(Exit::ReturnCaptured { reply, values }) => {
                if let Some(r) = reply { *r = map[r.0]; }
                for v in values { *v = map[v.0]; }
            }
            _ => {}
        }
    }
    true
}

fn remap_reg_in_op(op: &mut Op, map: &[Reg]) {
    let m = |r: &mut Reg| { *r = map[r.0]; };
    match op {
        Op::Const { dest, .. } | Op::MapNew { dest } | Op::BinaryNew { dest } => m(dest),
        Op::Array { dest, elements } | Op::Record { dest, fields: elements } => {
            m(dest); for e in elements { m(e); }
        }
        Op::Index { dest, source, index } => { m(dest); m(source); m(index); }
        Op::WithIndex { dest, source, index, value } => { m(dest); m(source); m(index); m(value); }
        Op::Slice { dest, source, start, end } => { m(dest); m(source); m(start); m(end); }
        Op::Len { dest, source }
        | Op::TextClone { dest, source }
        | Op::Clone { dest, source }
        | Op::VecFrom { dest, source }
        | Op::VecClear { dest, source }
        | Op::VecClone { dest, source }
        | Op::VecReverse { dest, source }
        | Op::Capacity { dest, source }
        | Op::Field { dest, source, .. }
        | Op::Test { dest, source, .. }
        | Op::Extract { dest, source, .. } => { m(dest); m(source); }
        Op::TextConcat { dest, left, right }
        | Op::BinaryConcat { dest, left, right }
        | Op::Equal { dest, left, right }
        | Op::Binary { dest, left, right, .. } => { m(dest); m(left); m(right); }
        Op::TextSplice { dest, source, start, end, replacement } => {
            m(dest); m(source); m(start); m(end); m(replacement);
        }
        Op::TextTruncate { dest, source, length } | Op::VecTruncate { dest, source, length } => {
            m(dest); m(source); m(length);
        }
        Op::TextQuery { dest, source, needle, .. } => { m(dest); m(source); m(needle); }
        Op::MapPut { dest, source, key, value } => { m(dest); m(source); m(key); m(value); }
        Op::MapGet { dest, source, key } => { m(dest); m(source); m(key); }
        Op::MapRemove { dest, updated, source, key } => { m(dest); m(updated); m(source); m(key); }
        Op::BinaryPush { dest, source, value }
        | Op::VecPush { dest, source, value }
        | Op::WithField { dest, source, value, .. } => { m(dest); m(source); m(value); }
        Op::VecNew { dest, capacity } => { m(dest); m(capacity); }
        Op::VecInsert { dest, source, index, value } => { m(dest); m(source); m(index); m(value); }
        Op::VecReserve { dest, source, additional } => { m(dest); m(source); m(additional); }
        Op::VecExtend { dest, source, other } => { m(dest); m(source); m(other); }
        Op::VecSwap { dest, source, left, right } => { m(dest); m(source); m(left); m(right); }
        Op::VecPop { dest, updated, source } => { m(dest); m(updated); m(source); }
        Op::VecRemove { dest, updated, source, index } => { m(dest); m(updated); m(source); m(index); }
        Op::Make { dest, payload, .. } => { m(dest); if let Some(p) = payload { m(p); } }
        Op::Unary { dest, value, .. } => { m(dest); m(value); }
        Op::Call { dest, args, .. } => { m(dest); for a in args { m(a); } }
        Op::CallUnit { args, .. } => { for a in args { m(a); } }
        Op::Phi { dest, sources } => { m(dest); for (_, s) in sources { m(s); } }
    }
}

fn compact_registers(func: &mut Function) {
    let mut defined = vec![false; func.kinds.len()];
    for &p in &func.parameters {
        defined[p.0] = true;
    }
    for b in &func.blocks {
        for op in &b.operations {
            for r in defined_register_iter(op) {
                defined[r.0] = true;
            }
        }
    }
    if defined.iter().all(|&d| d) {
        return;
    }
    let mut map = vec![Reg(0); func.kinds.len()];
    let mut new_kinds = Vec::with_capacity(func.kinds.len());
    for (old_idx, kind) in func.kinds.drain(..).enumerate() {
        if defined[old_idx] {
            let ni = new_kinds.len();
            map[old_idx] = Reg(ni);
            new_kinds.push(kind);
        }
    }
    func.kinds = new_kinds;
    remap_registers(func, &map);
}

fn remap_registers(func: &mut Function, map: &[Reg]) {
    for p in &mut func.parameters {
        *p = map[p.0];
    }
    for b in &mut func.blocks {
        for op in &mut b.operations {
            remap_reg_in_op(op, map);
        }
        match &mut b.exit {
            Some(Exit::Branch { condition, .. }) => *condition = map[condition.0],
            Some(Exit::Return(r)) => *r = map[r.0],
            Some(Exit::ReturnCaptured { reply, values }) => {
                if let Some(r) = reply { *r = map[r.0]; }
                for v in values { *v = map[v.0]; }
            }
            _ => {}
        }
    }
}

/// Fuses a non-escaping local `Vec` comprehension/producer loop directly into an
/// immediately following sequential fold/consumer loop (`for x in output { ... }`,
/// including multi-block conditional bodies such as `if pred(x) { acc = fold(acc, map(x)); }`)
/// for Cranelift JIT lowering, eliminating the intermediate `Vec` and second loop.
pub fn fuse_vec_producer_consumer_for_jit(
    func: &mut Function,
    is_pure_scalar_callee: &dyn Fn(&str) -> bool,
) -> bool {
    if func.blocks.len() < 8 || func.blocks.iter().any(|b| b.exit.is_none() || b.fault_target.is_some()) {
        return false;
    }
    let preds = compute_preds(func);

    // Build constant map for U64/I64 0 and 1 checks.
    let mut const_u64: Vec<Option<u64>> = vec![None; func.kinds.len()];
    let mut reg_def_block: Vec<Option<usize>> = vec![None; func.kinds.len()];
    for (bi, b) in func.blocks.iter().enumerate() {
        for op in &b.operations {
            for r in defined_register_iter(op) {
                reg_def_block[r.0] = Some(bi);
            }
            match op {
                Op::Const { dest, value: Value::U64(v) } => const_u64[dest.0] = Some(*v),
                Op::Const { dest, value: Value::I64(v) } if *v >= 0 => const_u64[dest.0] = Some(*v as u64),
                _ => {}
            }
        }
    }

    for p_pre in 0..func.blocks.len() {
        let Some(Exit::Jump(p_hdr_blk)) = func.blocks[p_pre].exit else { continue };
        let p_hdr = p_hdr_blk.0;
        if preds[p_hdr].len() != 2 {
            continue;
        }
        let p_latch = if preds[p_hdr][0] == p_pre {
            preds[p_hdr][1]
        } else if preds[p_hdr][1] == p_pre {
            preds[p_hdr][0]
        } else {
            continue;
        };
        let Some(Exit::Branch { yes: p_body_blk, no: c_pre_blk, .. }) = func.blocks[p_hdr].exit else { continue };
        let p_body_start = p_body_blk.0;
        let c_pre = c_pre_blk.0;
        if preds[c_pre] != [p_hdr] {
            continue;
        }
        let Some(Exit::Jump(c_hdr_blk)) = func.blocks[c_pre].exit else { continue };
        let c_hdr = c_hdr_blk.0;
        if preds[c_hdr].len() != 2 {
            continue;
        }
        let c_latch = if preds[c_hdr][0] == c_pre {
            preds[c_hdr][1]
        } else if preds[c_hdr][1] == c_pre {
            preds[c_hdr][0]
        } else {
            continue;
        };
        let Some(Exit::Branch { condition: c_cond, yes: c_body_blk, no: c_exit_blk }) = func.blocks[c_hdr].exit else { continue };
        let c_body_entry = c_body_blk.0;
        let c_exit = c_exit_blk.0;
        if preds[c_body_entry] != [c_hdr] || func.blocks[c_latch].exit != Some(Exit::Jump(Block(c_hdr))) {
            continue;
        }

        // Collect consumer loop body blocks (`c_body_blocks`): must be a closed acyclic sub-CFG
        // with unique entry `c_body_entry` and unique back-edge `c_latch -> c_hdr`.
        let mut c_body_blocks: HashSet<usize> = HashSet::new();
        let mut c_stack = vec![c_body_entry];
        let mut c_closed = true;
        while let Some(b) = c_stack.pop() {
            if b == c_hdr {
                continue;
            }
            if !c_body_blocks.insert(b) {
                continue;
            }
            match func.blocks[b].exit {
                Some(Exit::Jump(t)) => {
                    if t.0 == c_hdr {
                        if b != c_latch {
                            c_closed = false;
                            break;
                        }
                    } else {
                        c_stack.push(t.0);
                    }
                }
                Some(Exit::Branch { yes, no, .. }) => {
                    if yes.0 == c_hdr || no.0 == c_hdr {
                        c_closed = false;
                        break;
                    }
                    c_stack.push(yes.0);
                    c_stack.push(no.0);
                }
                _ => {
                    c_closed = false;
                    break;
                }
            }
        }
        if !c_closed
            || !c_body_blocks.contains(&c_latch)
            || c_body_blocks.contains(&p_pre)
            || c_body_blocks.contains(&p_hdr)
            || c_body_blocks.contains(&c_pre)
            || c_body_blocks.contains(&c_exit)
        {
            continue;
        }
        // Verify no external predecessor enters `c_body_blocks` (except `c_hdr -> c_body_entry`)
        // and that `c_body_blocks` is acyclic (no inner loops).
        let mut c_entry_ok = true;
        for &b in &c_body_blocks {
            if b == c_body_entry {
                continue;
            }
            if preds[b].iter().any(|p| !c_body_blocks.contains(p)) {
                c_entry_ok = false;
                break;
            }
        }
        if !c_entry_ok {
            continue;
        }
        let mut color: HashMap<usize, u8> = HashMap::new(); // 1=visiting, 2=done
        let mut dfs_stack: Vec<(usize, bool)> = vec![(c_body_entry, false)];
        let mut has_inner_cycle = false;
        while let Some((b, post)) = dfs_stack.pop() {
            if post {
                color.insert(b, 2);
                continue;
            }
            match color.get(&b).copied() {
                Some(2) => continue,
                Some(1) => {
                    has_inner_cycle = true;
                    break;
                }
                _ => {}
            }
            color.insert(b, 1);
            dfs_stack.push((b, true));
            match func.blocks[b].exit {
                Some(Exit::Jump(t)) if t.0 != c_hdr => {
                    if color.get(&t.0) == Some(&1) {
                        has_inner_cycle = true;
                        break;
                    }
                    dfs_stack.push((t.0, false));
                }
                Some(Exit::Branch { yes, no, .. }) => {
                    for t in [yes.0, no.0] {
                        if color.get(&t) == Some(&1) {
                            has_inner_cycle = true;
                            break;
                        }
                        dfs_stack.push((t, false));
                    }
                    if has_inner_cycle {
                        break;
                    }
                }
                _ => {}
            }
        }
        if has_inner_cycle {
            continue;
        }

        // Find `v0 = VecNew(0)` in `p_pre`.
        let vec_new = func.blocks[p_pre].operations.iter().enumerate().find_map(|(oi, op)| {
            if let Op::VecNew { dest, capacity } = op {
                if matches!(func.kinds[dest.0], ValueShape::Vector(_)) && const_u64[capacity.0] == Some(0) {
                    return Some((oi, *dest));
                }
            }
            None
        });
        let Some((vec_new_oi, v0)) = vec_new else { continue };

        // Find `v_phi = Phi [(p_pre, v0), (p_latch, v_next)]` in `p_hdr`.
        let v_phi_info = func.blocks[p_hdr].operations.iter().enumerate().find_map(|(oi, op)| {
            if let Op::Phi { dest, sources } = op {
                if sources.len() == 2 {
                    let s_pre = sources.iter().find(|(b, _)| b.0 == p_pre).map(|(_, r)| *r);
                    let s_lat = sources.iter().find(|(b, _)| b.0 == p_latch).map(|(_, r)| *r);
                    if s_pre == Some(v0) {
                        if let Some(v_next) = s_lat {
                            return Some((oi, *dest, v_next));
                        }
                    }
                }
            }
            None
        });
        let Some((v_phi_oi, v_phi, v_next)) = v_phi_info else { continue };

        // Validate `c_pre`: Len(v_phi) + pure Consts (acc0, k0, step, loop constants).
        let mut n_out: Option<Reg> = None;
        let mut k0: Option<Reg> = None;
        let mut c_pre_consts: Vec<(Reg, Value)> = Vec::new();
        let mut c_pre_ok = true;
        for op in &func.blocks[c_pre].operations {
            match op {
                Op::Len { dest, source } if *source == v_phi && n_out.is_none() => {
                    n_out = Some(*dest);
                }
                Op::Const { dest, value } => {
                    c_pre_consts.push((*dest, value.clone()));
                }
                _ => {
                    c_pre_ok = false;
                    break;
                }
            }
        }
        let Some(n_out) = n_out else { continue };
        if !c_pre_ok {
            continue;
        }
        let c_pre_const_regs: HashSet<Reg> = c_pre_consts.iter().map(|(r, _)| *r).collect();

        // Validate `c_hdr`: c_cond = Less(k_phi, n_out), 1 k_phi, 1 acc_phi, rest invariant Phis.
        let k_phi = func.blocks[c_hdr].operations.iter().find_map(|op| {
            if let Op::Binary { dest, op: crate::nested::Binary::Less, left, right } = op {
                if *dest == c_cond && *right == n_out {
                    return Some(*left);
                }
            }
            None
        });
        let Some(k_phi) = k_phi else { continue };

        let mut acc_phi_info: Option<(Reg, Reg, Reg)> = None; // (acc_phi, acc0, acc_next)
        let mut k_next: Option<Reg> = None;
        let mut inv_phis: Vec<(Reg, Reg)> = Vec::new(); // (phi_dest, pre_src)
        let mut c_hdr_ok = true;
        for op in &func.blocks[c_hdr].operations {
            match op {
                Op::Phi { dest, sources } => {
                    if sources.len() != 2 {
                        c_hdr_ok = false;
                        break;
                    }
                    let Some(&(_, s_pre)) = sources.iter().find(|(b, _)| b.0 == c_pre) else { c_hdr_ok = false; break };
                    let Some(&(_, s_lat)) = sources.iter().find(|(b, _)| b.0 == c_latch) else { c_hdr_ok = false; break };
                    if *dest == k_phi {
                        if const_u64[s_pre.0] != Some(0) {
                            c_hdr_ok = false;
                            break;
                        }
                        k0 = Some(s_pre);
                        k_next = Some(s_lat);
                    } else if s_lat == *dest {
                        inv_phis.push((*dest, s_pre));
                    } else if acc_phi_info.is_none()
                        && func.kinds[dest.0].is_copy_value()
                        && c_pre_const_regs.contains(&s_pre)
                    {
                        acc_phi_info = Some((*dest, s_pre, s_lat));
                    } else {
                        c_hdr_ok = false;
                        break;
                    }
                }
                Op::Binary { dest, op: crate::nested::Binary::Less, left, right }
                    if *dest == c_cond && *left == k_phi && *right == n_out => {}
                _ => {
                    c_hdr_ok = false;
                    break;
                }
            }
        }
        let (Some(_k0), Some(k_next), Some((acc_phi, acc0, acc_next))) = (k0, k_next, acc_phi_info) else {
            continue;
        };
        if !c_hdr_ok {
            continue;
        }

        // Find `k_next = Add(k_phi, 1)` in `c_latch`.
        let k_inc_oi = func.blocks[c_latch].operations.iter().enumerate().find_map(|(oi, op)| {
            if let Op::Binary { dest, op: crate::nested::Binary::Add, left, right } = op {
                if *dest == k_next && *left == k_phi && const_u64[right.0] == Some(1) {
                    return Some(oi);
                }
            }
            None
        });
        let Some(k_inc_oi) = k_inc_oi else { continue };

        // Collect producer loop body blocks (`p_blocks`).
        let mut p_blocks: HashSet<usize> = HashSet::new();
        let mut stack = vec![p_body_start];
        let mut p_closed = true;
        while let Some(b) = stack.pop() {
            if b == p_hdr {
                continue;
            }
            if !p_blocks.insert(b) {
                continue;
            }
            match func.blocks[b].exit {
                Some(Exit::Jump(t)) => {
                    if t.0 == p_hdr {
                        if b != p_latch {
                            p_closed = false;
                            break;
                        }
                    } else {
                        stack.push(t.0);
                    }
                }
                Some(Exit::Branch { yes, no, .. }) => {
                    if yes.0 == p_hdr || no.0 == p_hdr {
                        p_closed = false;
                        break;
                    }
                    stack.push(yes.0);
                    stack.push(no.0);
                }
                _ => {
                    p_closed = false;
                    break;
                }
            }
        }
        if !p_closed
            || !p_blocks.contains(&p_latch)
            || p_blocks.contains(&c_pre)
            || p_blocks.contains(&c_hdr)
            || p_blocks.iter().any(|b| c_body_blocks.contains(b))
        {
            continue;
        }

        // Validate all blocks in `c_body_blocks`:
        // - Single `elem_reg = Index(v_phi, k_phi)` in `c_body_entry`
        // - Single `k_next = Add(k_phi, 1)` at `(c_latch, k_inc_oi)`
        // - All other ops are pure scalar ops/calls/copy-value Phis
        // - `acc_next` is defined in `c_body_blocks`
        // - All operands resolve to `elem_reg`, `acc_phi`, `c_body_defs`, `c_pre` consts,
        //   or values defined before `p_hdr`.
        let inv_map: HashMap<Reg, Reg> = inv_phis.iter().copied().collect();
        let mut elem_info: Option<(usize, Reg)> = None; // (op_idx in c_body_entry, elem_reg)
        let mut c_body_defs: HashSet<Reg> = HashSet::new();
        let mut c_body_ok = true;
        for &bi in &c_body_blocks {
            for (oi, op) in func.blocks[bi].operations.iter().enumerate() {
                for r in defined_register_iter(op) {
                    c_body_defs.insert(r);
                }
                if bi == c_latch && oi == k_inc_oi {
                    continue;
                }
                match op {
                    Op::Index { dest, source, index }
                        if bi == c_body_entry
                            && elem_info.is_none()
                            && (*source == v_phi || inv_map.get(source) == Some(&v_phi))
                            && *index == k_phi =>
                    {
                        elem_info = Some((oi, *dest));
                    }
                    Op::Phi { dest, sources }
                        if func.kinds[dest.0].is_copy_value()
                            && sources.iter().all(|(b, _)| c_body_blocks.contains(&b.0)) => {}
                    Op::Const { .. } | Op::Binary { .. } | Op::Unary { .. } | Op::Equal { .. } => {}
                    Op::Clone { source, .. } if func.kinds[source.0].is_copy_value() => {}
                    Op::Call { name, .. } if is_pure_scalar_callee(name) => {}
                    _ => {
                        c_body_ok = false;
                        break;
                    }
                }
            }
            if !c_body_ok {
                break;
            }
        }
        let Some((elem_oi, elem_reg)) = elem_info else { continue };
        if !c_body_ok || !c_body_defs.contains(&acc_next) {
            continue;
        }

        let mut c_loop_blocks: HashSet<usize> = c_body_blocks.clone();
        c_loop_blocks.insert(c_pre);
        c_loop_blocks.insert(c_hdr);

        for &bi in &c_body_blocks {
            for (oi, op) in func.blocks[bi].operations.iter().enumerate() {
                if (bi == c_body_entry && oi == elem_oi) || (bi == c_latch && oi == k_inc_oi) {
                    continue;
                }
                for r in operand_iter(op) {
                    let eff = inv_map.get(&r).copied().unwrap_or(r);
                    if eff == elem_reg || eff == acc_phi || c_pre_const_regs.contains(&eff) {
                        continue;
                    }
                    if eff == v_phi || eff == k_phi || eff == k_next {
                        c_body_ok = false;
                        break;
                    }
                    if c_body_defs.contains(&eff) {
                        continue;
                    }
                    if let Some(def_b) = reg_def_block[eff.0] {
                        if c_loop_blocks.contains(&def_b) || p_blocks.contains(&def_b) || def_b == p_hdr {
                            c_body_ok = false;
                            break;
                        }
                    }
                }
                if !c_body_ok {
                    break;
                }
            }
            if let Some(Exit::Branch { condition, .. }) = func.blocks[bi].exit {
                let eff = inv_map.get(&condition).copied().unwrap_or(condition);
                if eff == v_phi || eff == k_phi || eff == k_next {
                    c_body_ok = false;
                } else if eff != elem_reg
                    && eff != acc_phi
                    && !c_pre_const_regs.contains(&eff)
                    && !c_body_defs.contains(&eff)
                {
                    if let Some(def_b) = reg_def_block[eff.0] {
                        if c_loop_blocks.contains(&def_b) || p_blocks.contains(&def_b) || def_b == p_hdr {
                            c_body_ok = false;
                        }
                    }
                }
            }
            if !c_body_ok {
                break;
            }
        }
        if !c_body_ok {
            continue;
        }

        // Find the single `VecPush(v_phi, push_elem)` in `p_blocks`, and ensure the
        // producer loop has no observable side effects that fusion could reorder across traps.
        let mut pushes: Vec<(usize, usize, Reg, Reg)> = Vec::new();
        let mut p_body_pure = true;
        for &bi in &p_blocks {
            for (oi, op) in func.blocks[bi].operations.iter().enumerate() {
                match op {
                    Op::VecPush { dest, source, value } if *source == v_phi => {
                        pushes.push((bi, oi, *dest, *value));
                    }
                    Op::Const { .. }
                    | Op::Phi { .. }
                    | Op::Binary { .. }
                    | Op::Unary { .. }
                    | Op::Equal { .. }
                    | Op::Len { .. }
                    | Op::Index { .. }
                    | Op::Field { .. }
                    | Op::Clone { .. }
                    | Op::Slice { .. } => {}
                    Op::Call { name, .. } if is_pure_scalar_callee(name) => {}
                    _ => {
                        p_body_pure = false;
                        break;
                    }
                }
            }
            if !p_body_pure {
                break;
            }
        }
        if !p_body_pure || pushes.len() != 1 {
            continue;
        }
        let (push_blk, push_oi, v_push, push_elem) = pushes[0];

        // Check filtered merge (`merge_blk` has `v_next = Phi [(push_blk, v_push), (skip_blk, v_phi)]`)
        // or unfiltered (`v_next == v_push` and `push_blk == p_latch`).
        let merge_info: Option<(usize, usize, usize)> = if v_next == v_push {
            if push_blk != p_latch {
                continue;
            }
            None
        } else {
            let Some(Exit::Jump(merge_b)) = func.blocks[push_blk].exit else { continue };
            let m = merge_b.0;
            if !p_blocks.contains(&m) || preds[m].len() != 2 {
                continue;
            }
            let skip_blk = if preds[m][0] == push_blk {
                preds[m][1]
            } else if preds[m][1] == push_blk {
                preds[m][0]
            } else {
                continue;
            };
            let found_merge = func.blocks[m].operations.iter().enumerate().find_map(|(oi, op)| {
                if let Op::Phi { dest, sources } = op {
                    if *dest == v_next && sources.len() == 2 {
                        let s_p = sources.iter().find(|(b, _)| b.0 == push_blk).map(|(_, r)| *r);
                        let s_s = sources.iter().find(|(b, _)| b.0 == skip_blk).map(|(_, r)| *r);
                        if s_p == Some(v_push) && s_s == Some(v_phi) {
                            return Some((m, oi, skip_blk));
                        }
                    }
                }
                None
            });
            let Some(mi) = found_merge else { continue };
            Some(mi)
        };

        // Ensure `v0`, `v_phi`, `v_push`, `v_next` have NO other uses anywhere in `func`.
        let vec_regs: HashSet<Reg> = [v0, v_phi, v_push, v_next].into_iter().collect();
        let mut vec_escapes = false;
        for (bi, b) in func.blocks.iter().enumerate() {
            if c_loop_blocks.contains(&bi) {
                continue;
            }
            for (oi, op) in b.operations.iter().enumerate() {
                if bi == p_pre && oi == vec_new_oi { continue; }
                if bi == p_hdr && oi == v_phi_oi { continue; }
                if bi == push_blk && oi == push_oi { continue; }
                if merge_info.is_some_and(|(m, moi, _)| bi == m && oi == moi) { continue; }
                if operand_iter(op).any(|r| vec_regs.contains(&r)) {
                    vec_escapes = true;
                    break;
                }
            }
            match &b.exit {
                Some(Exit::Return(r)) | Some(Exit::Branch { condition: r, .. }) if vec_regs.contains(r) => {
                    vec_escapes = true;
                }
                Some(Exit::ReturnCaptured { reply, values })
                    if reply.iter().chain(values).any(|r| vec_regs.contains(r)) =>
                {
                    vec_escapes = true;
                }
                _ => {}
            }
            if vec_escapes {
                break;
            }
        }
        if vec_escapes {
            continue;
        }

        // All preconditions verified! Perform the in-place CFG splice fusion rewrite.
        // 1. Remove `v0 = VecNew` from `p_pre` and hoist `c_pre`'s Consts into `p_pre`.
        func.blocks[p_pre].operations.remove(vec_new_oi);
        for (dest, value) in c_pre_consts {
            func.blocks[p_pre].operations.push(Op::Const { dest, value });
        }

        // 2. Remove `elem_reg = Index(v_phi, k_phi)` from `c_body_entry` and `k_next = Add(k_phi, 1)` from `c_latch`.
        if c_body_entry == c_latch {
            if elem_oi > k_inc_oi {
                func.blocks[c_body_entry].operations.remove(elem_oi);
                func.blocks[c_body_entry].operations.remove(k_inc_oi);
            } else {
                func.blocks[c_body_entry].operations.remove(k_inc_oi);
                func.blocks[c_body_entry].operations.remove(elem_oi);
            }
        } else {
            func.blocks[c_body_entry].operations.remove(elem_oi);
            func.blocks[c_latch].operations.remove(k_inc_oi);
        }

        // 3. Substitute `elem_reg -> push_elem` and `inv_phis` inside `c_body_blocks`.
        for &bi in &c_body_blocks {
            for op in &mut func.blocks[bi].operations {
                replace_reg_in_op(op, elem_reg, push_elem);
                for &(phi_r, pre_r) in &inv_phis {
                    replace_reg_in_op(op, phi_r, pre_r);
                }
            }
            if let Some(Exit::Branch { condition, .. }) = &mut func.blocks[bi].exit {
                if *condition == elem_reg {
                    *condition = push_elem;
                }
                for &(phi_r, pre_r) in &inv_phis {
                    if *condition == phi_r {
                        *condition = pre_r;
                    }
                }
            }
        }

        // 4. Splice `c_body_blocks` in place of `VecPush` in `push_blk`:
        //    - `push_blk` keeps ops `[0..push_oi]` and jumps to `c_body_entry`.
        //    - `push_blk`'s tail ops `[push_oi+1..]` and original exit move to the end of `c_latch`.
        let push_tail: Vec<Op> = func.blocks[push_blk].operations.drain(push_oi..).skip(1).collect();
        let push_orig_exit = func.blocks[push_blk].exit.replace(Exit::Jump(Block(c_body_entry)));
        func.blocks[c_latch].operations.extend(push_tail);
        func.blocks[c_latch].exit = push_orig_exit;

        // 5. Rewire accumulator Phis and predecessor labels in `merge_blk` (if filtered) and `p_hdr`.
        if let Some((m, moi, skip_blk)) = merge_info {
            let acc_merge = if func.kinds[n_out.0] == func.kinds[acc_phi.0] {
                n_out
            } else {
                let r = Reg(func.kinds.len());
                func.kinds.push(func.kinds[acc_phi.0].clone());
                r
            };
            for (oi, op) in func.blocks[m].operations.iter_mut().enumerate() {
                if oi == moi {
                    *op = Op::Phi {
                        dest: acc_merge,
                        sources: vec![(Block(c_latch), acc_next), (Block(skip_blk), acc_phi)],
                    };
                } else if let Op::Phi { sources, .. } = op {
                    for (b, _) in sources.iter_mut() {
                        if b.0 == push_blk {
                            *b = Block(c_latch);
                        }
                    }
                }
            }
            func.blocks[p_hdr].operations[v_phi_oi] = Op::Phi {
                dest: acc_phi,
                sources: vec![(Block(p_pre), acc0), (Block(p_latch), acc_merge)],
            };
        } else {
            for (oi, op) in func.blocks[p_hdr].operations.iter_mut().enumerate() {
                if oi == v_phi_oi {
                    *op = Op::Phi {
                        dest: acc_phi,
                        sources: vec![(Block(p_pre), acc0), (Block(c_latch), acc_next)],
                    };
                } else if let Op::Phi { sources, .. } = op {
                    for (b, _) in sources.iter_mut() {
                        if b.0 == p_latch {
                            *b = Block(c_latch);
                        }
                    }
                }
            }
        }

        // 6. Redirect `p_hdr`'s false exit directly to `c_exit` and update any `c_exit` Phi pred `c_hdr -> p_hdr`.
        if let Some(Exit::Branch { no, .. }) = &mut func.blocks[p_hdr].exit {
            *no = Block(c_exit);
        }
        for op in &mut func.blocks[c_exit].operations {
            if let Op::Phi { sources, .. } = op {
                for (b, _) in sources.iter_mut() {
                    if b.0 == c_hdr {
                        *b = Block(p_hdr);
                    }
                }
            }
        }

        // 7. Clear `c_pre` and `c_hdr` before replacing remaining invariant Phi uses.
        for &cb in &[c_pre, c_hdr] {
            func.blocks[cb].operations.clear();
            func.blocks[cb].exit = Some(Exit::Trap);
        }
        for &(phi_r, pre_r) in &inv_phis {
            replace_reg_uses(func, phi_r, pre_r);
        }

        prune_unreachable_blocks(func);
        prune_dead_pure_ops(func);
        return true;
    }

    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::nested::{verify, BasicBlock, Signature};

    #[test]
    fn record_field_uses_surviving_value_after_phi_chain_is_removed() {
        // Block numbers may be in either order even when the CFG is acyclic.
        for (first, last) in [(Block(1), Block(2)), (Block(2), Block(1))] {
            let record = ValueShape::Struct {
                name: "Frame".into(),
                fields: vec![("saved".into(), ValueShape::U64)],
            };
            let entry = BasicBlock { operations: vec![], exit: Some(Exit::Jump(first)), fault_target: None };
            let forward = BasicBlock {
                operations: vec![Op::Phi { dest: Reg(1), sources: vec![(Block(0), Reg(0))] }],
                exit: Some(Exit::Jump(last)), fault_target: None,
            };
            let pack = BasicBlock {
                operations: vec![
                    Op::Phi { dest: Reg(2), sources: vec![(first, Reg(1))] },
                    Op::Record { dest: Reg(3), fields: vec![Reg(2)] },
                ],
                exit: Some(Exit::Return(Reg(3))), fault_target: None,
            };
            let mut func = Function {
                name: "pack".into(),
                signature: Signature { parameters: vec![ValueShape::U64], result: Some(record.clone()) },
                parameters: vec![Reg(0)],
                kinds: vec![ValueShape::U64, ValueShape::U64, ValueShape::U64, record],
                blocks: if first == Block(1) { vec![entry, forward, pack] } else { vec![entry, pack, forward] },
                captures: vec![], recoverable: false, file: None, locations: vec![], const_tables: vec![], borrowed_params: vec![],
            };
            let signatures = HashMap::from([(func.name.clone(), func.signature.clone())]);
            verify(&func, &signatures).unwrap();
            assert!(simplify_function_inner(&mut func));
            assert!(func.blocks.iter().flat_map(|b| &b.operations).any(|op|
                matches!(op, Op::Record { fields, .. } if fields == &func.parameters)));
            compact_registers(&mut func);
            verify(&func, &signatures).unwrap();
        }
    }
}
