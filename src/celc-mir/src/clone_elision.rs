//! MEM-08 / MEM-09: Typed MIR Last-Use Clone Elision & Automatic Move Pass.
//!
//! Uses exact backward CFG liveness to identify `Op::Clone`, `Op::VecClone`,
//! and `Op::TextClone` instructions where:
//! 1. `source` is strictly dead after the clone (never read again on any path,
//!    including loop back-edges and successor `Op::Phi` nodes).
//! 2. `dest` and `source` are single-definition SSA registers of identical
//!    `ValueShape`.
//!
//! Under these invariants, replacing every use of `dest` with `source` and
//! removing the clone instruction is 100% semantics-preserving across all
//! backends (MIR interpreter, Bytecode VM, Cranelift JIT, LLVM AOT) while
//! eliminating deep heap copies and reference-count churn.

use crate::nested::{self, Exit, Function, Op, Reg};
use std::collections::{HashMap, HashSet, VecDeque};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CloneElisionStats {
    pub clones_elided: usize,
    pub vec_clones_elided: usize,
    pub text_clones_elided: usize,
}

impl CloneElisionStats {
    pub fn total(&self) -> usize {
        self.clones_elided + self.vec_clones_elided + self.text_clones_elided
    }
}

fn clone_elision_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| {
        !matches!(
            std::env::var("CEL_CLONE_ELISION").as_deref(),
            Ok("0" | "false" | "FALSE" | "off" | "OFF")
        )
    })
}

/// Run last-use clone elision across all lowered MIR functions.
/// Supports `CEL_CLONE_ELISION=0` for A/B verification (`AUD-14`).
pub fn elide_redundant_clones(functions: &mut [Function]) -> CloneElisionStats {
    elide_redundant_clones_with_switch(functions, clone_elision_enabled())
}

pub fn elide_redundant_clones_with_switch(functions: &mut [Function], enabled: bool) -> CloneElisionStats {
    let mut stats = CloneElisionStats::default();
    if !enabled {
        return stats;
    }
    for f in functions {
        elide_function(f, &mut stats);
    }
    stats
}

/// Elide read-only borrow clones (`Op::Clone`, `Op::VecClone`, `Op::TextClone`) along
/// straight-line single-predecessor regions where `dest` is only consumed by pure
/// read-only operations producing scalar/copy outputs (`!contains_heap() && is_copy_value()`)
/// and `source` is never mutated before `dest`'s final read.
pub fn elide_readonly_borrow_clones(functions: &mut [Function]) -> CloneElisionStats {
    elide_readonly_borrow_clones_with_switch(functions, clone_elision_enabled())
}

pub fn elide_readonly_borrow_clones_with_switch(
    functions: &mut [Function],
    enabled: bool,
) -> CloneElisionStats {
    let mut stats = CloneElisionStats::default();
    if !enabled {
        return stats;
    }
    for f in functions {
        elide_readonly_borrow_function(f, &mut stats);
    }
    stats
}

fn exit_uses(exit: &Exit, out: &mut HashSet<Reg>) {
    match exit {
        Exit::Return(r) => {
            out.insert(*r);
        }
        Exit::ReturnCaptured { reply, values } => {
            if let Some(r) = reply {
                out.insert(*r);
            }
            for &v in values {
                out.insert(v);
            }
        }
        Exit::Branch { condition, .. } => {
            out.insert(*condition);
        }
        Exit::ReturnUnit | Exit::Jump(_) | Exit::Trap => {}
    }
}

fn elide_function(f: &mut Function, stats: &mut CloneElisionStats) {
    if f.blocks.is_empty() || f.kinds.is_empty() {
        return;
    }
    // AUD-14 fast-path: skip def-use & liveness analysis entirely if function has zero clone ops.
    let has_clone_candidate = f.blocks.iter().any(|b| {
        b.operations
            .iter()
            .any(|op| matches!(op, Op::Clone { .. } | Op::VecClone { .. } | Op::TextClone { .. }))
    });
    if !has_clone_candidate {
        return;
    }

    let mut def_counts = vec![0usize; f.kinds.len()];
    for &p in &f.parameters {
        if p.0 < def_counts.len() {
            def_counts[p.0] += 1;
        }
    }
    for block in &f.blocks {
        for op in &block.operations {
            for r in nested::defined_register_iter(op) {
                if r.0 < def_counts.len() {
                    def_counts[r.0] += 1;
                }
            }
        }
    }

    let Some(live_out) = compute_liveness(f) else { return; };
    let alias_facts = crate::alias_safety::FunctionAliasFacts::analyze(f);

    let mut pending_stats=CloneElisionStats::default();
    let mut replacements: HashMap<Reg, Reg> = HashMap::new();
    let mut replaced_sources: HashSet<Reg> = HashSet::new();
    let mut removed_ops: HashSet<(usize, usize)> = HashSet::new();

    for (block_idx, block) in f.blocks.iter().enumerate() {
        let mut live = live_out[block_idx].clone();
        if let Some(exit) = &block.exit {
            exit_uses(exit, &mut live);
        }

        for (op_idx, op) in block.operations.iter().enumerate().rev() {
            if matches!(op, Op::Phi { .. }) {
                for d in nested::defined_register_iter(op) {
                    live.remove(&d);
                }
                continue;
            }
            let candidate = match op {
                Op::Clone { dest, source } => Some((*dest, *source, 0u8)),
                Op::VecClone { dest, source } => Some((*dest, *source, 1u8)),
                Op::TextClone { dest, source } => Some((*dest, *source, 2u8)),
                _ => None,
            };

            if let Some((dest, source, kind)) = candidate {
                let same_kind = dest.0 < f.kinds.len()
                    && source.0 < f.kinds.len()
                    && f.kinds[dest.0] == f.kinds[source.0];
                let ssa_ok = dest != source
                    && def_counts[dest.0] == 1
                    && def_counts[source.0] == 1
                    && !replacements.contains_key(&dest)
                    && !replaced_sources
                        .iter()
                        .any(|&prev| prev == source || alias_facts.may_share_handle(prev, source));
                if same_kind && ssa_ok && alias_facts.can_elide_clone(source, &live) {
                    replacements.insert(dest, source);
                    replaced_sources.insert(source);
                    removed_ops.insert((block_idx, op_idx));
                    match kind {
                        0 => pending_stats.clones_elided += 1,
                        1 => pending_stats.vec_clones_elided += 1,
                        _ => pending_stats.text_clones_elided += 1,
                    }
                    live.remove(&dest);
                    live.insert(source);
                    continue;
                }
            }

            for d in nested::defined_register_iter(op) {
                live.remove(&d);
            }
            for u in nested::operand_iter(op) {
                live.insert(u);
            }
        }
    }

    apply_replacements_and_compact(f, &replacements, &removed_ops, pending_stats, stats);
}

fn resolve_reg(mut r: Reg, map: &HashMap<Reg, Reg>) -> Reg {
    let mut steps = 0usize;
    while let Some(&next) = map.get(&r) {
        r = next;
        steps += 1;
        if steps > map.len() {
            break;
        }
    }
    r
}

fn is_pure_readonly_copy_out_op(op: &Op, kinds: &[ crate::sum_layout::ValueShape ]) -> bool {
    let op_ok = matches!(
        op,
        Op::Len { .. }
            | Op::Capacity { .. }
            | Op::TextQuery { .. }
            | Op::Equal { .. }
            | Op::Binary { .. }
            | Op::Unary { .. }
            | Op::Test { .. }
            | Op::Extract { .. }
            | Op::Field { .. }
            | Op::Index { .. }
            | Op::MapGet { .. }
    );
    if !op_ok {
        return false;
    }
    let mut has_def = false;
    for d in nested::defined_register_iter(op) {
        has_def = true;
        let Some(shape) = kinds.get(d.0) else {
            return false;
        };
        if !shape.is_copy_value() || shape.contains_heap() {
            return false;
        }
    }
    has_def
}

#[inline]
fn op_preserves_source_immutably(op: &Op, kinds: &[ crate::sum_layout::ValueShape ]) -> bool {
    matches!(
        op,
        Op::Clone { .. } | Op::VecClone { .. } | Op::TextClone { .. }
    ) || is_pure_readonly_copy_out_op(op, kinds)
}

#[allow(clippy::too_many_arguments)]
fn can_elide_readonly_borrow(
    f: &Function,
    block_idx: usize,
    op_idx: usize,
    dest: Reg,
    source: Reg,
    live_out: &[HashSet<Reg>],
    pred_counts: &[usize],
    alias_facts: &crate::alias_safety::FunctionAliasFacts,
    replacements: &HashMap<Reg, Reg>,
    removed_ops: &HashSet<(usize, usize)>,
) -> bool {
    let root_src = resolve_reg(source, replacements);
    if root_src == dest {
        return false;
    }
    let mut cur_b = block_idx;
    let mut start_op = op_idx + 1;
    let mut seen_src_mutation = false;
    let mut hops = 0usize;
    let mut visited = [usize::MAX; 17];
    visited[0] = cur_b;

    loop {
        let blk = &f.blocks[cur_b];
        for (idx, op_j) in blk.operations.iter().enumerate().skip(start_op) {
            if removed_ops.contains(&(cur_b, idx)) {
                continue;
            }
            if nested::defined_register_iter(op_j)
                .any(|d| d == dest || d == source || d == root_src)
            {
                return false;
            }
            let mut uses_dest = false;
            let mut uses_src = false;
            for u in nested::operand_iter(op_j) {
                let ru = resolve_reg(u, replacements);
                if ru == dest {
                    uses_dest = true;
                }
                if ru == root_src || ru == source || alias_facts.may_share_handle(ru, root_src) {
                    uses_src = true;
                }
            }
            if uses_dest && (seen_src_mutation || !is_pure_readonly_copy_out_op(op_j, &f.kinds)) {
                return false;
            }
            if uses_src && !op_preserves_source_immutably(op_j, &f.kinds) {
                seen_src_mutation = true;
            }
        }

        let Some(exit) = &blk.exit else {
            return false;
        };
        let mut exit_set = HashSet::new();
        exit_uses(exit, &mut exit_set);
        if exit_set
            .into_iter()
            .any(|r| resolve_reg(r, replacements) == dest)
        {
            return false;
        }

        let dest_live_out = live_out[cur_b]
            .iter()
            .any(|&r| resolve_reg(r, replacements) == dest);
        if !dest_live_out {
            return true;
        }
        if seen_src_mutation || hops >= 16 {
            return false;
        }
        let Exit::Jump(next_blk) = exit else {
            return false;
        };
        let nb = next_blk.0;
        if nb >= f.blocks.len()
            || pred_counts[nb] != 1
            || visited[..=hops].contains(&nb)
            || f.blocks[nb]
                .operations
                .iter()
                .any(|op| matches!(op, Op::Phi { .. }))
        {
            return false;
        }
        hops += 1;
        visited[hops] = nb;
        cur_b = nb;
        start_op = 0;
    }
}

fn elide_readonly_borrow_function(f: &mut Function, stats: &mut CloneElisionStats) {
    if f.blocks.is_empty() || f.kinds.is_empty() {
        return;
    }
    let has_clone_candidate = f.blocks.iter().any(|b| {
        b.operations
            .iter()
            .any(|op| matches!(op, Op::Clone { .. } | Op::VecClone { .. } | Op::TextClone { .. }))
    });
    if !has_clone_candidate {
        return;
    }

    let mut def_counts = vec![0usize; f.kinds.len()];
    for &p in &f.parameters {
        if p.0 < def_counts.len() {
            def_counts[p.0] += 1;
        }
    }
    let mut pred_counts = vec![0usize; f.blocks.len()];
    for block in &f.blocks {
        for op in &block.operations {
            for r in nested::defined_register_iter(op) {
                if r.0 < def_counts.len() {
                    def_counts[r.0] += 1;
                }
            }
        }
        match &block.exit {
            Some(Exit::Jump(to)) => {
                if to.0 < pred_counts.len() {
                    pred_counts[to.0] += 1;
                }
            }
            Some(Exit::Branch { yes, no, .. }) => {
                if yes.0 < pred_counts.len() {
                    pred_counts[yes.0] += 1;
                }
                if no.0 < pred_counts.len() {
                    pred_counts[no.0] += 1;
                }
            }
            _ => {}
        }
    }

    let Some(live_out) = compute_liveness(f) else {
        return;
    };
    let alias_facts = crate::alias_safety::FunctionAliasFacts::analyze(f);

    let mut pending_stats = CloneElisionStats::default();
    let mut replacements: HashMap<Reg, Reg> = HashMap::new();
    let mut removed_ops: HashSet<(usize, usize)> = HashSet::new();

    for (block_idx, block) in f.blocks.iter().enumerate() {
        for (op_idx, op) in block.operations.iter().enumerate().rev() {
            let candidate = match op {
                Op::Clone { dest, source } => Some((*dest, *source, 0u8)),
                Op::VecClone { dest, source } => Some((*dest, *source, 1u8)),
                Op::TextClone { dest, source } => Some((*dest, *source, 2u8)),
                _ => None,
            };
            let Some((dest, source, kind)) = candidate else {
                continue;
            };
            let same_kind = dest.0 < f.kinds.len()
                && source.0 < f.kinds.len()
                && f.kinds[dest.0] == f.kinds[source.0];
            let ssa_ok = dest != source
                && def_counts[dest.0] == 1
                && def_counts[source.0] == 1
                && !replacements.contains_key(&dest);
            if same_kind
                && ssa_ok
                && can_elide_readonly_borrow(
                    f,
                    block_idx,
                    op_idx,
                    dest,
                    source,
                    &live_out,
                    &pred_counts,
                    &alias_facts,
                    &replacements,
                    &removed_ops,
                )
            {
                let target = resolve_reg(source, &replacements);
                replacements.insert(dest, target);
                removed_ops.insert((block_idx, op_idx));
                match kind {
                    0 => pending_stats.clones_elided += 1,
                    1 => pending_stats.vec_clones_elided += 1,
                    _ => pending_stats.text_clones_elided += 1,
                }
            }
        }
    }

    apply_replacements_and_compact(f, &replacements, &removed_ops, pending_stats, stats);
}

fn apply_replacements_and_compact(
    f: &mut Function,
    replacements: &HashMap<Reg, Reg>,
    removed_ops: &HashSet<(usize, usize)>,
    pending_stats: CloneElisionStats,
    stats: &mut CloneElisionStats,
) {
    if replacements.is_empty() {
        return;
    }

    // Compress chains once. Long sequences of last-use clones used to
    // resolve the same suffix repeatedly (quadratic compiler work).
    let mut resolved = HashMap::with_capacity(replacements.len());
    let mut chain=Vec::new();
    for &start in replacements.keys() {
        if resolved.contains_key(&start){continue;}
        let mut cur=start;
        chain.clear();
        while let Some(&next)=replacements.get(&cur){
            if let Some(&root)=resolved.get(&cur){cur=root;break;}
            chain.push(cur);
            cur=next;
            // Verified SSA makes cycles impossible. Keep this a hard
            // conservative escape rather than hanging on malformed MIR.
            if chain.len()>replacements.len(){return;}
        }
        for &reg in &chain{resolved.insert(reg,cur);}
    }

    stats.clones_elided+=pending_stats.clones_elided;
    stats.vec_clones_elided+=pending_stats.vec_clones_elided;
    stats.text_clones_elided+=pending_stats.text_clones_elided;
    let remap = |r: &mut Reg| {
        if let Some(&target) = resolved.get(r) {
            *r = target;
        }
    };

    let sync_locs = f.locations.len() == f.blocks.len();
    for (block_idx, block) in f.blocks.iter_mut().enumerate() {
        let mut kept = Vec::with_capacity(block.operations.len());
        let mut kept_locs = if sync_locs {
            Vec::with_capacity(f.locations[block_idx].len())
        } else {
            Vec::new()
        };
        let old_locs = if sync_locs {
            std::mem::take(&mut f.locations[block_idx])
        } else {
            Vec::new()
        };
        let mut loc_iter = old_locs.into_iter();
        for (op_idx, mut op) in block.operations.drain(..).enumerate() {
            let loc = loc_iter.next();
            if removed_ops.contains(&(block_idx, op_idx)) {
                continue;
            }
            remap_op_operands(&mut op, &resolved);
            kept.push(op);
            if sync_locs {
                if let Some(l) = loc {
                    kept_locs.push(l);
                }
            }
        }
        block.operations = kept;
        if sync_locs {
            f.locations[block_idx] = kept_locs;
        }

        if let Some(exit) = &mut block.exit {
            match exit {
                Exit::Return(r) => remap(r),
                Exit::ReturnCaptured { reply, values } => {
                    if let Some(r) = reply {
                        remap(r);
                    }
                    for v in values {
                        remap(v);
                    }
                }
                Exit::Branch { condition, .. } => remap(condition),
                Exit::ReturnUnit | Exit::Jump(_) | Exit::Trap => {}
            }
        }
    }

    // Compact `f.kinds` and renumber remaining registers densely so every
    // register ID in `0..f.kinds.len()` has a valid definition.
    let mut new_id: HashMap<Reg, Reg> = HashMap::with_capacity(f.kinds.len());
    let mut new_kinds = Vec::with_capacity(f.kinds.len());
    for (old_idx, kind) in f.kinds.iter().enumerate() {
        let old_reg = Reg(old_idx);
        if resolved.contains_key(&old_reg) {
            continue;
        }
        let next = Reg(new_kinds.len());
        new_id.insert(old_reg, next);
        new_kinds.push(kind.clone());
    }
    f.kinds = new_kinds;
    for param in &mut f.parameters {
        if let Some(&r) = new_id.get(param) {
            *param = r;
        }
    }
    for block in &mut f.blocks {
        for op in &mut block.operations {
            remap_op_defs(op, &new_id);
            remap_op_operands(op, &new_id);
        }
        if let Some(exit) = &mut block.exit {
            match exit {
                Exit::Return(r) => {
                    if let Some(&nr) = new_id.get(r) {
                        *r = nr;
                    }
                }
                Exit::ReturnCaptured { reply, values } => {
                    if let Some(r) = reply {
                        if let Some(&nr) = new_id.get(r) {
                            *r = nr;
                        }
                    }
                    for v in values {
                        if let Some(&nr) = new_id.get(v) {
                            *v = nr;
                        }
                    }
                }
                Exit::Branch { condition, .. } => {
                    if let Some(&nr) = new_id.get(condition) {
                        *condition = nr;
                    }
                }
                Exit::ReturnUnit | Exit::Jump(_) | Exit::Trap => {}
            }
        }
    }
}

pub(crate) fn remap_op_defs(op: &mut Op, map: &HashMap<Reg, Reg>) {
    let r = |reg: &mut Reg| {
        if let Some(&target) = map.get(reg) {
            *reg = target;
        }
    };
    match op {
        Op::VecPop { dest, updated, .. }
        | Op::VecRemove { dest, updated, .. }
        | Op::MapRemove { dest, updated, .. } => {
            r(dest);
            r(updated);
        }
        Op::Const { dest, .. }
        | Op::Array { dest, .. }
        | Op::Index { dest, .. }
        | Op::WithIndex { dest, .. }
        | Op::Slice { dest, .. }
        | Op::Len { dest, .. }
        | Op::TextConcat { dest, .. }
        | Op::TextClone { dest, .. }
        | Op::TextSplice { dest, .. }
        | Op::TextTruncate { dest, .. }
        | Op::TextQuery { dest, .. }
        | Op::Clone { dest, .. }
        | Op::VecNew { dest, .. }
        | Op::MapNew { dest }
        | Op::MapPut { dest, .. }
        | Op::MapGet { dest, .. }
        | Op::BinaryNew { dest }
        | Op::BinaryPush { dest, .. }
        | Op::BinaryConcat { dest, .. }
        | Op::VecFrom { dest, .. }
        | Op::VecPush { dest, .. }
        | Op::VecInsert { dest, .. }
        | Op::VecReserve { dest, .. }
        | Op::VecClear { dest, .. }
        | Op::VecClone { dest, .. }
        | Op::VecExtend { dest, .. }
        | Op::VecTruncate { dest, .. }
        | Op::VecReverse { dest, .. }
        | Op::VecSwap { dest, .. }
        | Op::Capacity { dest, .. }
        | Op::Record { dest, .. }
        | Op::Field { dest, .. }
        | Op::WithField { dest, .. }
        | Op::Make { dest, .. }
        | Op::Test { dest, .. }
        | Op::Extract { dest, .. }
        | Op::Equal { dest, .. }
        | Op::Binary { dest, .. }
        | Op::Unary { dest, .. }
        | Op::Call { dest, .. }
        | Op::Phi { dest, .. } => r(dest),
        Op::CallUnit { .. } => {}
    }
}

// Optimization only: resource exhaustion keeps the original verified MIR.
const MAX_LIVENESS_WORK:usize=8_388_608;
fn compute_liveness(f: &Function) -> Option<Vec<HashSet<Reg>>> {
    let n = f.blocks.len();
    let mut live_in = vec![HashSet::new(); n];
    let mut live_out = vec![HashSet::new(); n];
    let mut block_use = vec![HashSet::new(); n];
    let mut block_def = vec![HashSet::new(); n];
    let mut successors=vec![Vec::new();n];
    let mut predecessors=vec![Vec::new();n];
    let mut edge_uses=vec![HashSet::new();n];
    for (idx, block) in f.blocks.iter().enumerate() {
        for op in &block.operations {
            if let Op::Phi { dest, sources } = op {
                block_def[idx].insert(*dest);
                // Phi sources are uses on their incoming edge only.
                for (pred,reg) in sources{
                    edge_uses.get_mut(pred.0)?.insert(*reg);
                }
                continue;
            }
            for u in nested::operand_iter(op) {
                if !block_def[idx].contains(&u) { block_use[idx].insert(u); }
            }
            block_def[idx].extend(nested::defined_register_iter(op));
        }
        if let Some(exit) = &block.exit {
            let mut uses = HashSet::new();
            exit_uses(exit, &mut uses);
            block_use[idx].extend(uses.into_iter().filter(|u|!block_def[idx].contains(u)));
            match exit {
                Exit::Jump(to)=>successors[idx].push(to.0),
                Exit::Branch{yes,no,..}=>successors[idx].extend([yes.0,no.0]),
                _=>{}
            }
            for &to in &successors[idx]{predecessors.get_mut(to)?.push(idx);}
        }
    }

    // Revisit only predecessors whose successor's live-in changed.
    // Charge before cloning/unioning sets so hostile CFGs cannot allocate
    // an unbounded amount of liveness data.
    let mut queue:VecDeque<_>=(0..n).rev().collect();
    let mut queued=vec![true;n];
    let mut work=0usize;
    let mut retained=0usize;
    while let Some(idx)=queue.pop_front(){
        queued[idx]=false;
        let cost=successors[idx].iter().fold(
            1usize.saturating_add(edge_uses[idx].len()).saturating_add(block_use[idx].len()),
            |cost,&to|cost.saturating_add(live_in[to].len()));
        work=work.saturating_add(cost.saturating_mul(2));
        if work>MAX_LIVENESS_WORK{return None;}
        let mut out=edge_uses[idx].clone();
        for &to in &successors[idx]{out.extend(live_in[to].iter().copied());}
        let mut entry=block_use[idx].clone();
        entry.extend(out.iter().copied().filter(|reg|!block_def[idx].contains(reg)));
        retained=retained.saturating_sub(live_in[idx].len()+live_out[idx].len())
            .saturating_add(entry.len()+out.len());
        if retained>MAX_LIVENESS_WORK{return None;}
        live_out[idx]=out;
        if entry!=live_in[idx]{
            live_in[idx]=entry;
            for &pred in &predecessors[idx]{
                if !queued[pred]{queued[pred]=true;queue.push_back(pred);}
            }
        }
    }
    Some(live_out)
}

pub(crate) fn remap_op_operands(op: &mut Op, map: &HashMap<Reg, Reg>) {
    let r = |reg: &mut Reg| {
        if let Some(&target) = map.get(reg) {
            *reg = target;
        }
    };
    match op {
        Op::Const { .. } | Op::MapNew { .. } | Op::BinaryNew { .. } => {}
        Op::Array { elements, .. } | Op::Record { fields: elements, .. } => {
            for e in elements {
                r(e);
            }
        }
        Op::Index { source, index, .. } | Op::VecRemove { source, index, .. } => {
            r(source);
            r(index);
        }
        Op::WithIndex {
            source,
            index,
            value,
            ..
        }
        | Op::VecInsert {
            source,
            index,
            value,
            ..
        } => {
            r(source);
            r(index);
            r(value);
        }
        Op::Slice {
            source, start, end, ..
        } => {
            r(source);
            r(start);
            r(end);
        }
        Op::Len { source, .. }
        | Op::Capacity { source, .. }
        | Op::TextClone { source, .. }
        | Op::Clone { source, .. }
        | Op::VecFrom { source, .. }
        | Op::VecClear { source, .. }
        | Op::VecClone { source, .. }
        | Op::VecReverse { source, .. }
        | Op::VecPop { source, .. }
        | Op::Field { source, .. }
        | Op::Test { source, .. }
        | Op::Extract { source, .. } => r(source),
        Op::TextConcat { left, right, .. }
        | Op::BinaryConcat { left, right, .. }
        | Op::Equal { left, right, .. }
        | Op::Binary { left, right, .. } => {
            r(left);
            r(right);
        }
        Op::TextSplice {
            source,
            start,
            end,
            replacement,
            ..
        } => {
            r(source);
            r(start);
            r(end);
            r(replacement);
        }
        Op::TextTruncate { source, length, .. } | Op::VecTruncate { source, length, .. } => {
            r(source);
            r(length);
        }
        Op::TextQuery { source, needle, .. } => {
            r(source);
            r(needle);
        }
        Op::MapPut {
            source, key, value, ..
        } => {
            r(source);
            r(key);
            r(value);
        }
        Op::MapGet { source, key, .. } | Op::MapRemove { source, key, .. } => {
            r(source);
            r(key);
        }
        Op::BinaryPush { source, value, .. }
        | Op::VecPush { source, value, .. }
        | Op::WithField { source, value, .. } => {
            r(source);
            r(value);
        }
        Op::VecNew { capacity, .. } => r(capacity),
        Op::VecReserve {
            source, additional, ..
        } => {
            r(source);
            r(additional);
        }
        Op::VecExtend { source, other, .. } => {
            r(source);
            r(other);
        }
        Op::VecSwap {
            source,
            left,
            right,
            ..
        } => {
            r(source);
            r(left);
            r(right);
        }
        Op::Make { payload, .. } => {
            if let Some(p) = payload {
                r(p);
            }
        }
        Op::Unary { value, .. } => r(value),
        Op::Call { args, .. } | Op::CallUnit { args, .. } => {
            for a in args {
                r(a);
            }
        }
        Op::Phi { sources, .. } => {
            for (_, reg) in sources {
                r(reg);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::nested::{BasicBlock, Signature};
    use crate::sum_layout::ValueShape;

    #[test]
    fn elides_last_use_clone_and_preserves_live_clone() {
        let vec_shape = ValueShape::Vector(Box::new(ValueShape::I64));

        // Case 1: source Reg(0) is still live after VecClone -> MUST preserve clone.
        let mut live_fn = Function {
            name: "keep_clone".into(),
            signature: Signature {
                parameters: vec![vec_shape.clone()],
                result: Some(ValueShape::U64),
            },
            parameters: vec![Reg(0)],
            kinds: vec![
                vec_shape.clone(),
                vec_shape.clone(),
                ValueShape::U64,
                ValueShape::U64,
                ValueShape::U64,
            ],
            blocks: vec![BasicBlock {
                operations: vec![
                    Op::VecClone {
                        dest: Reg(1),
                        source: Reg(0),
                    },
                    Op::Len {
                        dest: Reg(2),
                        source: Reg(1),
                    },
                    Op::Len {
                        dest: Reg(3),
                        source: Reg(0),
                    },
                    Op::Binary {
                        dest: Reg(4),
                        op: nested::Binary::Add,
                        left: Reg(2),
                        right: Reg(3),
                    },
                ],
                exit: Some(Exit::Return(Reg(4))),
            }],
            captures: vec![],
            recoverable: false,
            file: None,
            locations: vec![],const_tables:Vec::new(),borrowed_params:Vec::new(),
        };
        let mut st = CloneElisionStats::default();
        elide_function(&mut live_fn, &mut st);
        assert_eq!(st.total(), 0, "must preserve clone when source is still live");

        // Case 2: source Reg(0) is dead after VecClone -> MUST elide clone and remap Reg(1) -> Reg(0).
        let mut dead_fn = Function {
            name: "elide_clone".into(),
            signature: Signature {
                parameters: vec![vec_shape.clone()],
                result: Some(ValueShape::U64),
            },
            parameters: vec![Reg(0)],
            kinds: vec![vec_shape.clone(), vec_shape, ValueShape::U64],
            blocks: vec![BasicBlock {
                operations: vec![
                    Op::VecClone {
                        dest: Reg(1),
                        source: Reg(0),
                    },
                    Op::Len {
                        dest: Reg(2),
                        source: Reg(1),
                    },
                ],
                exit: Some(Exit::Return(Reg(2))),
            }],
            captures: vec![],
            recoverable: false,
            file: None,
            locations: vec![],const_tables:Vec::new(),borrowed_params:Vec::new(),
        };
        elide_function(&mut dead_fn, &mut st);
        assert_eq!(st.vec_clones_elided, 1, "must elide last-use VecClone");
        assert_eq!(dead_fn.blocks[0].operations.len(), 1);
        assert_eq!(
            dead_fn.blocks[0].operations[0],
            Op::Len {
                dest: Reg(1),
                source: Reg(0),
            }
        );
    }

    #[test]
    fn elides_last_use_text_clone_and_generic_clone() {
        let mut st = CloneElisionStats::default();
        let mut text_fn = Function {
            name: "elide_text_clone".into(),
            signature: Signature {
                parameters: vec![ValueShape::Text],
                result: Some(ValueShape::Text),
            },
            parameters: vec![Reg(0)],
            kinds: vec![ValueShape::Text, ValueShape::Text],
            blocks: vec![BasicBlock {
                operations: vec![Op::TextClone {
                    dest: Reg(1),
                    source: Reg(0),
                }],
                exit: Some(Exit::Return(Reg(1))),
            }],
            captures: vec![],
            recoverable: false,
            file: None,
            locations: vec![],
            const_tables: Vec::new(), borrowed_params: Vec::new(),
        };
        elide_function(&mut text_fn, &mut st);
        assert_eq!(st.text_clones_elided, 1);
        assert!(text_fn.blocks[0].operations.is_empty());
        assert_eq!(text_fn.blocks[0].exit, Some(Exit::Return(Reg(0))));

        let map_shape = ValueShape::Map(Box::new(ValueShape::I64));
        let mut map_fn = Function {
            name: "elide_generic_clone".into(),
            signature: Signature {
                parameters: vec![map_shape.clone()],
                result: Some(map_shape.clone()),
            },
            parameters: vec![Reg(0)],
            kinds: vec![map_shape.clone(), map_shape],
            blocks: vec![BasicBlock {
                operations: vec![Op::Clone {
                    dest: Reg(1),
                    source: Reg(0),
                }],
                exit: Some(Exit::Return(Reg(1))),
            }],
            captures: vec![],
            recoverable: false,
            file: None,
            locations: vec![],
            const_tables: Vec::new(), borrowed_params: Vec::new(),
        };
        elide_function(&mut map_fn, &mut st);
        assert_eq!(st.clones_elided, 1);
        assert!(map_fn.blocks[0].operations.is_empty());
        assert_eq!(map_fn.blocks[0].exit, Some(Exit::Return(Reg(0))));
    }

    #[test]
    fn preserves_clone_when_source_is_loop_live_in() {
        // Block 0 -> Block 1 (loop): clones Reg(0) into Reg(1), then branches back to Block 1.
        // Because Reg(0) is live across the loop back-edge, VecClone MUST NOT be elided.
        let vec_shape = ValueShape::Vector(Box::new(ValueShape::U64));
        let mut loop_fn = Function {
            name: "loop_live_clone".into(),
            signature: Signature {
                parameters: vec![vec_shape.clone(), ValueShape::Bool],
                result: Some(ValueShape::U64),
            },
            parameters: vec![Reg(0), Reg(1)],
            kinds: vec![vec_shape.clone(), ValueShape::Bool, vec_shape, ValueShape::U64],
            blocks: vec![
                BasicBlock {
                    operations: vec![],
                    exit: Some(Exit::Jump(nested::Block(1))),
                },
                BasicBlock {
                    operations: vec![
                        Op::VecClone {
                            dest: Reg(2),
                            source: Reg(0),
                        },
                        Op::Len {
                            dest: Reg(3),
                            source: Reg(2),
                        },
                    ],
                    exit: Some(Exit::Branch {
                        condition: Reg(1),
                        yes: nested::Block(1),
                        no: nested::Block(2),
                    }),
                },
                BasicBlock {
                    operations: vec![],
                    exit: Some(Exit::Return(Reg(3))),
                },
            ],
            captures: vec![],
            recoverable: false,
            file: None,
            locations: vec![],
            const_tables: Vec::new(), borrowed_params: Vec::new(),
        };
        let mut st = CloneElisionStats::default();
        elide_function(&mut loop_fn, &mut st);
        assert_eq!(st.total(), 0, "loop live-in source must prevent clone elision");
    }

    #[test]
    fn preserves_clone_when_source_used_in_phi_edge() {
        // Block 0 clones Reg(0) into Reg(2), branches to Block 1 (uses Reg(2)) or Block 2 (passes Reg(0) into Phi).
        let vec_shape = ValueShape::Vector(Box::new(ValueShape::U64));
        let mut phi_fn = Function {
            name: "phi_live_clone".into(),
            signature: Signature {
                parameters: vec![vec_shape.clone(), ValueShape::Bool],
                result: Some(vec_shape.clone()),
            },
            parameters: vec![Reg(0), Reg(1)],
            kinds: vec![vec_shape.clone(), ValueShape::Bool, vec_shape.clone(), vec_shape],
            blocks: vec![
                BasicBlock {
                    operations: vec![Op::VecClone {
                        dest: Reg(2),
                        source: Reg(0),
                    }],
                    exit: Some(Exit::Branch {
                        condition: Reg(1),
                        yes: nested::Block(1),
                        no: nested::Block(2),
                    }),
                },
                BasicBlock {
                    operations: vec![],
                    exit: Some(Exit::Jump(nested::Block(3))),
                },
                BasicBlock {
                    operations: vec![],
                    exit: Some(Exit::Jump(nested::Block(3))),
                },
                BasicBlock {
                    operations: vec![Op::Phi {
                        dest: Reg(3),
                        sources: vec![(nested::Block(1), Reg(2)), (nested::Block(2), Reg(0))],
                    }],
                    exit: Some(Exit::Return(Reg(3))),
                },
            ],
            captures: vec![],
            recoverable: false,
            file: None,
            locations: vec![],
            const_tables: Vec::new(), borrowed_params: Vec::new(),
        };
        let mut st = CloneElisionStats::default();
        elide_function(&mut phi_fn, &mut st);
        assert_eq!(st.total(), 0, "Phi incoming edge using source must preserve clone");
    }

    #[test]
    fn elides_chained_last_use_clones_in_single_pass() {
        let mut chain_fn = Function {
            name: "chained_clone".into(),
            signature: Signature {
                parameters: vec![ValueShape::Text],
                result: Some(ValueShape::Text),
            },
            parameters: vec![Reg(0)],
            kinds: vec![ValueShape::Text, ValueShape::Text, ValueShape::Text],
            blocks: vec![BasicBlock {
                operations: vec![
                    Op::TextClone { dest: Reg(1), source: Reg(0) },
                    Op::TextClone { dest: Reg(2), source: Reg(1) },
                ],
                exit: Some(Exit::Return(Reg(2))),
            }],
            captures: vec![],
            recoverable: false,
            file: None,
            locations: vec![],
            const_tables: Vec::new(), borrowed_params: Vec::new(),
        };
        let mut st = CloneElisionStats::default();
        elide_function(&mut chain_fn, &mut st);
        assert_eq!(st.text_clones_elided, 2);
        assert!(chain_fn.blocks[0].operations.is_empty());
        assert_eq!(chain_fn.blocks[0].exit, Some(Exit::Return(Reg(0))));
    }

    #[test]
    fn clone_elision_ab_switch_reduces_clones_and_preserves_semantics() {
        let vec_shape = ValueShape::Vector(Box::new(ValueShape::I64));
        let map_shape = ValueShape::Map(Box::new(ValueShape::I64));

        // Build two functions:
        // - f_elidable: has 1 elidable VecClone, 1 elidable TextClone, 1 elidable generic Clone,
        //   and 1 live VecClone (source Reg(0) is still read after the clone).
        // - f_live_only: has 1 live TextClone that MUST be preserved.
        let baseline = vec![
            Function {
                name: "f_mixed".into(),
                signature: Signature {
                    parameters: vec![vec_shape.clone(), ValueShape::Text, map_shape.clone()],
                    result: Some(ValueShape::U64),
                },
                parameters: vec![Reg(0), Reg(1), Reg(2)],
                kinds: vec![
                    vec_shape.clone(), // 0: live vec param
                    ValueShape::Text,  // 1: dead-after-clone text param
                    map_shape.clone(), // 2: dead-after-clone map param
                    vec_shape.clone(), // 3: live clone of 0
                    vec_shape.clone(), // 4: last-use clone of 3
                    ValueShape::Text,  // 5: last-use clone of 1
                    map_shape.clone(), // 6: last-use clone of 2
                    ValueShape::U64,   // 7
                    ValueShape::U64,   // 8
                    ValueShape::U64,   // 9
                    ValueShape::U64,   // 10
                    ValueShape::U64,   // 11
                    ValueShape::U64,   // 12
                ],
                blocks: vec![BasicBlock {
                    operations: vec![
                        Op::VecClone { dest: Reg(3), source: Reg(0) },
                        Op::VecClone { dest: Reg(4), source: Reg(3) },
                        Op::TextClone { dest: Reg(5), source: Reg(1) },
                        Op::Clone { dest: Reg(6), source: Reg(2) },
                        Op::Len { dest: Reg(7), source: Reg(0) },
                        Op::Len { dest: Reg(8), source: Reg(4) },
                        Op::Len { dest: Reg(9), source: Reg(5) },
                        Op::Len { dest: Reg(10), source: Reg(6) },
                        Op::Binary { dest: Reg(11), op: nested::Binary::Add, left: Reg(7), right: Reg(8) },
                        Op::Binary { dest: Reg(12), op: nested::Binary::Add, left: Reg(9), right: Reg(10) },
                    ],
                    exit: Some(Exit::Return(Reg(12))),
                }],
                captures: vec![],
                recoverable: false,
                file: None,
                locations: vec![],
                const_tables: Vec::new(), borrowed_params: Vec::new(),
            },
            Function {
                name: "f_live_only".into(),
                signature: Signature {
                    parameters: vec![ValueShape::Text],
                    result: Some(ValueShape::U64),
                },
                parameters: vec![Reg(0)],
                kinds: vec![ValueShape::Text, ValueShape::Text, ValueShape::U64, ValueShape::U64, ValueShape::U64],
                blocks: vec![BasicBlock {
                    operations: vec![
                        Op::TextClone { dest: Reg(1), source: Reg(0) },
                        Op::Len { dest: Reg(2), source: Reg(0) },
                        Op::Len { dest: Reg(3), source: Reg(1) },
                        Op::Binary { dest: Reg(4), op: nested::Binary::Add, left: Reg(2), right: Reg(3) },
                    ],
                    exit: Some(Exit::Return(Reg(4))),
                }],
                captures: vec![],
                recoverable: false,
                file: None,
                locations: vec![],
                const_tables: Vec::new(), borrowed_params: Vec::new(),
            },
        ];

        let count_clones = |fns: &[Function]| -> usize {
            fns.iter()
                .flat_map(|f| f.blocks.iter())
                .flat_map(|b| b.operations.iter())
                .filter(|op| matches!(op, Op::VecClone { .. } | Op::TextClone { .. } | Op::Clone { .. }))
                .count()
        };

        // A: Clone elision OFF via injectable switch
        let before_clones = count_clones(&baseline);
        assert_eq!(before_clones, 5);
        let mut disabled = baseline.clone();
        let stats_off = elide_redundant_clones_with_switch(&mut disabled, false);
        assert_eq!(stats_off.total(), 0);
        assert_eq!(count_clones(&disabled), before_clones);
        assert_eq!(disabled[0].blocks[0].operations, baseline[0].blocks[0].operations);

        // B: Clone elision ON via injectable switch
        let mut optimized = baseline.clone();
        let stats_on = elide_redundant_clones_with_switch(&mut optimized, true);
        let after_clones = count_clones(&optimized);
        assert_eq!(stats_on.vec_clones_elided, 1);
        assert_eq!(stats_on.text_clones_elided, 1);
        assert_eq!(stats_on.clones_elided, 1);
        assert_eq!(stats_on.total(), 3);
        assert_eq!(after_clones, before_clones - 3);
        // Both live clones must survive (1 in f_mixed, 1 in f_live_only).
        assert_eq!(after_clones, 2);

        // Verify every elided clone's downstream register uses were rewritten to its source register:
        // Reg(4)->Reg(3), Reg(5)->Reg(1), Reg(6)->Reg(2), while live Reg(3) clone of Reg(0) remains.
        let ops = &optimized[0].blocks[0].operations;
        assert!(ops.contains(&Op::VecClone { dest: Reg(3), source: Reg(0) }));
        assert!(ops.contains(&Op::Len { dest: Reg(4), source: Reg(0) }));
        assert!(ops.contains(&Op::Len { dest: Reg(5), source: Reg(3) }));
        assert!(ops.contains(&Op::Len { dest: Reg(6), source: Reg(1) }));
        assert!(ops.contains(&Op::Len { dest: Reg(7), source: Reg(2) }));
        assert_eq!(optimized[0].blocks[0].exit, Some(Exit::Return(Reg(9))));

        // Second pass must be strictly idempotent.
        let stats_second = elide_redundant_clones_with_switch(&mut optimized, true);
        assert_eq!(stats_second.total(), 0);
    }


    #[test]
    fn readonly_borrow_clone_elision_handles_jump_chain_and_rejects_prior_mutation() {
        let map_shape = ValueShape::Map(Box::new(ValueShape::Struct {
            name: "Entry".into(),
            fields: vec![
                ("key".into(), ValueShape::HeapText),
                ("value".into(), ValueShape::U64),
            ],
        }));
        let opt_u64 = ValueShape::Option(Box::new(ValueShape::U64));

        // 1. Inlined `maps:get_or(clone(m), clone(k), 0)` Jump-chain pattern followed by `maps:put(m, k, 1)`:
        // B0: r2 = Clone(r0), r3 = TextClone(r1), Jump(B1)
        // B1: r4 = MapGet(r2, r3) [Option<u64>], r5 = Test(r4, Some), Branch(r5, B2, B3)
        // B2: r6 = Extract(r4, Some), Jump(B4)
        // B3: r7 = Const(0), Jump(B4)
        // B4: r8 = Phi((B2, r6), (B3, r7)), r9 = MapPut(r0, r1, r8), Return(r9)
        let mut jump_fn = Function {
            name: "inlined_get_or_then_put".into(),
            signature: Signature {
                parameters: vec![map_shape.clone(), ValueShape::HeapText],
                result: Some(map_shape.clone()),
            },
            parameters: vec![Reg(0), Reg(1)],
            kinds: vec![
                map_shape.clone(),      // 0: m
                ValueShape::HeapText,   // 1: k
                map_shape.clone(),      // 2: clone(m)
                ValueShape::HeapText,   // 3: clone(k)
                opt_u64.clone(),        // 4: opt
                ValueShape::Bool,       // 5: cond
                ValueShape::U64,        // 6: v
                ValueShape::U64,        // 7: 0
                ValueShape::U64,        // 8: phi
                map_shape.clone(),      // 9: updated map
            ],
            blocks: vec![
                BasicBlock {
                    operations: vec![
                        Op::Clone { dest: Reg(2), source: Reg(0) },
                        Op::TextClone { dest: Reg(3), source: Reg(1) },
                    ],
                    exit: Some(Exit::Jump(nested::Block(1))),
                },
                BasicBlock {
                    operations: vec![
                        Op::MapGet { dest: Reg(4), source: Reg(2), key: Reg(3) },
                        Op::Test { dest: Reg(5), source: Reg(4), variant: crate::sum_layout::SumVariant::Some },
                    ],
                    exit: Some(Exit::Branch {
                        condition: Reg(5),
                        yes: nested::Block(2),
                        no: nested::Block(3),
                    }),
                },
                BasicBlock {
                    operations: vec![Op::Extract {
                        dest: Reg(6),
                        source: Reg(4),
                        variant: crate::sum_layout::SumVariant::Some,
                    }],
                    exit: Some(Exit::Jump(nested::Block(4))),
                },
                BasicBlock {
                    operations: vec![Op::Const {
                        dest: Reg(7),
                        value: crate::sum_layout::Value::U64(0),
                    }],
                    exit: Some(Exit::Jump(nested::Block(4))),
                },
                BasicBlock {
                    operations: vec![
                        Op::Phi {
                            dest: Reg(8),
                            sources: vec![(nested::Block(2), Reg(6)), (nested::Block(3), Reg(7))],
                        },
                        Op::MapPut {
                            dest: Reg(9),
                            source: Reg(0),
                            key: Reg(1),
                            value: Reg(8),
                        },
                    ],
                    exit: Some(Exit::Return(Reg(9))),
                },
            ],
            captures: vec![],
            recoverable: false,
            file: None,
            locations: vec![],
            const_tables: Vec::new(),
            borrowed_params: Vec::new(),
        };

        let stats = elide_readonly_borrow_clones_with_switch(std::slice::from_mut(&mut jump_fn), true);
        assert_eq!(stats.clones_elided, 1);
        assert_eq!(stats.text_clones_elided, 1);
        assert!(jump_fn.blocks[0].operations.is_empty());

        // 2. Mutation BEFORE read must NOT elide clone:
        // r2 = Clone(r0); r3 = Const(9); r4 = MapPut(r0, r1, r3); r5 = MapGet(r2, r1);
        let mut mut_before_read = Function {
            name: "mut_before_read".into(),
            signature: Signature {
                parameters: vec![map_shape.clone(), ValueShape::HeapText],
                result: Some(opt_u64.clone()),
            },
            parameters: vec![Reg(0), Reg(1)],
            kinds: vec![
                map_shape.clone(),
                ValueShape::HeapText,
                map_shape.clone(),
                ValueShape::U64,
                map_shape.clone(),
                opt_u64.clone(),
            ],
            blocks: vec![BasicBlock {
                operations: vec![
                    Op::Clone { dest: Reg(2), source: Reg(0) },
                    Op::Const { dest: Reg(3), value: crate::sum_layout::Value::U64(9) },
                    Op::MapPut { dest: Reg(4), source: Reg(0), key: Reg(1), value: Reg(3) },
                    Op::MapGet { dest: Reg(5), source: Reg(2), key: Reg(1) },
                ],
                exit: Some(Exit::Return(Reg(5))),
            }],
            captures: vec![],
            recoverable: false,
            file: None,
            locations: vec![],
            const_tables: Vec::new(),
            borrowed_params: Vec::new(),
        };
        let stats2 = elide_readonly_borrow_clones_with_switch(
            std::slice::from_mut(&mut mut_before_read),
            true,
        );
        assert_eq!(stats2.total(), 0, "must preserve clone when source is mutated before read");

        // 3. Mutation through a sibling Field projection sharing the same underlying handle
        //    BEFORE read must also NOT elide clone:
        // r2 = Field(r0, 0); r3 = Clone(r2); r4 = Field(r0, 0); r5 = Const(9);
        // r6 = MapPut(r4, r1, r5); r7 = MapGet(r3, r1);
        let holder_shape = ValueShape::Struct {
            name: "Holder".into(),
            fields: vec![("m".into(), map_shape.clone())],
        };
        let mut alias_mut_before_read = Function {
            name: "alias_mut_before_read".into(),
            signature: Signature {
                parameters: vec![holder_shape.clone(), ValueShape::HeapText],
                result: Some(opt_u64.clone()),
            },
            parameters: vec![Reg(0), Reg(1)],
            kinds: vec![
                holder_shape,
                ValueShape::HeapText,
                map_shape.clone(),
                map_shape.clone(),
                map_shape.clone(),
                ValueShape::U64,
                map_shape,
                opt_u64,
            ],
            blocks: vec![BasicBlock {
                operations: vec![
                    Op::Field { dest: Reg(2), source: Reg(0), index: 0 },
                    Op::Clone { dest: Reg(3), source: Reg(2) },
                    Op::Field { dest: Reg(4), source: Reg(0), index: 0 },
                    Op::Const { dest: Reg(5), value: crate::sum_layout::Value::U64(9) },
                    Op::MapPut { dest: Reg(6), source: Reg(4), key: Reg(1), value: Reg(5) },
                    Op::MapGet { dest: Reg(7), source: Reg(3), key: Reg(1) },
                ],
                exit: Some(Exit::Return(Reg(7))),
            }],
            captures: vec![],
            recoverable: false,
            file: None,
            locations: vec![],
            const_tables: Vec::new(),
            borrowed_params: Vec::new(),
        };
        let stats3 = elide_readonly_borrow_clones_with_switch(
            std::slice::from_mut(&mut alias_mut_before_read),
            true,
        );
        assert_eq!(
            stats3.total(),
            0,
            "must preserve clone when sibling projection sharing handle is mutated before read"
        );
    }
}
