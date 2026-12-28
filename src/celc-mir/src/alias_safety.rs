//! Unified MIR handle-uniqueness, aggregate-root provenance, and inter-procedural
//! borrowed-parameter refinement shared across `clone_elision`, `vector_liveness`,
//! and Cranelift JIT (`analyze_binary_slices` / `DirectSend`).
//!
//! Enforces the physical uniqueness invariant required by Arena-backed containers
//! (`TextArena`, `JitVec`, `CowBinary`, `OrderedMap`): an operation may mutate a
//! `source` handle in-place (`moved = 1`) or elide an explicit `Clone(source)` iff
//! no other surviving variable—neither in the caller's parent frame (`param_aliased`),
//! nor an enclosing aggregate root (`alias_roots`), nor a surviving sibling/sub-projection
//! of the same handle (`may_share_handle`)—shares that `u64` handle after the operation
//! (modulo an immediately enclosing `Field -> Mutate -> WithField` overwrite chain on the
//! exact mutated field).

use crate::nested::{self, Exit, Function, Op, Reg};
use std::collections::{HashMap, HashSet};

pub struct FunctionAliasFacts {
    /// True iff register `r` may hold a caller-retained read-only handle from a borrowed parameter.
    pub param_aliased: Vec<bool>,
    /// Local non-Copy registers whose underlying `u64` Arena handle(s) may be shared with `r`.
    pub alias_roots: Vec<Vec<Reg>>,
    /// Direct `Op::Field { dest: r, source: parent, index }` provenance for `Field -> Mutate -> WithField` chains
    /// and disjoint sibling-field disambiguation.
    pub field_origin: Vec<Option<(Reg, usize)>>,
    /// Direct `Op::Index` / `Op::Clone` / `Op::VecClone` / `Op::TextClone` container source.
    pub elidable_read_source: Vec<Option<Reg>>,
    /// Transitive container/clone sources reachable via `>= 1` elidable read/clone hop
    /// (accounts for multi-hop `Clone`/`VecClone`/`TextClone`/`Index` + `Field`/`Phi` chains
    /// elided by Cranelift JIT `find_elided_clones` at read-only call sites).
    elidable_read_sources: Vec<Vec<Reg>>,
    /// True iff two distinct fields/elements inside aggregate register `r` itself may share
    /// an underlying `u64` Arena handle (e.g. `Record([x, x])` or `WithField(s, 0, Field(s, 1))`).
    self_aliased: Vec<bool>,
    /// Set of `dest` registers of `Op::Field { dest, source: parent, index: f_idx }` for which
    /// no CFG path after that extraction (stopping at `parent`'s defining block when `parent` is
    /// not read by a `Phi` in that block) can reach either a whole-value use of `parent` or
    /// another `Op::Field { source: parent, index: f_idx }`.
    disjoint_field_extractions: HashSet<Reg>,
}

fn push_unique(vec: &mut Vec<Reg>, r: Reg) -> bool {
    if vec.contains(&r) {
        false
    } else {
        vec.push(r);
        true
    }
}

fn extend_roots_from_operand(
    dest: Reg,
    src: Reg,
    is_non_copy: &[bool],
    param_aliased: &mut [bool],
    alias_roots: &mut [Vec<Reg>],
) -> bool {
    if !is_non_copy[src.0] {
        return false;
    }
    let mut changed = false;
    if param_aliased[src.0] && !param_aliased[dest.0] {
        param_aliased[dest.0] = true;
        changed = true;
    }
    if src != dest && push_unique(&mut alias_roots[dest.0], src) {
        changed = true;
    }
    let inherited = alias_roots[src.0].clone();
    for r in inherited {
        if r != dest && push_unique(&mut alias_roots[dest.0], r) {
            changed = true;
        }
    }
    changed
}

fn field_path_from_slice(
    mut reg: Reg,
    ancestor: Reg,
    field_origin: &[Option<(Reg, usize)>],
) -> Option<Vec<usize>> {
    let mut rev_path = Vec::new();
    for _ in 0..32 {
        if reg == ancestor {
            rev_path.reverse();
            return Some(rev_path);
        }
        let (parent, idx) = field_origin.get(reg.0).copied().flatten()?;
        rev_path.push(idx);
        reg = parent;
    }
    None
}

fn shares_handle_raw(
    a: Reg,
    b: Reg,
    alias_roots: &[Vec<Reg>],
    field_origin: &[Option<(Reg, usize)>],
    self_aliased: &[bool],
) -> bool {
    if a == b {
        return true;
    }
    if a.0 >= alias_roots.len() || b.0 >= alias_roots.len() {
        return false;
    }
    if alias_roots[a.0].contains(&b) || alias_roots[b.0].contains(&a) {
        return true;
    }
    for &r in &alias_roots[a.0] {
        if alias_roots[b.0].contains(&r) {
            if r.0 < self_aliased.len() && !self_aliased[r.0] {
                if let (Some(pa), Some(pb)) = (
                    field_path_from_slice(a, r, field_origin),
                    field_path_from_slice(b, r, field_origin),
                ) {
                    if pa.iter().zip(&pb).any(|(ia, ib)| ia != ib) {
                        continue;
                    }
                }
            }
            return true;
        }
    }
    false
}

fn compute_dominators(bcount: usize, succs: &[Vec<usize>]) -> Vec<Vec<u64>> {
    if bcount == 0 {
        return Vec::new();
    }
    let words = bcount.div_ceil(64);
    let mut preds: Vec<Vec<usize>> = vec![Vec::new(); bcount];
    for (b, ss) in succs.iter().enumerate() {
        for &s in ss {
            if s < bcount {
                preds[s].push(b);
            }
        }
    }
    let mut reachable = vec![false; bcount];
    let mut queue = std::collections::VecDeque::new();
    reachable[0] = true;
    queue.push_back(0usize);
    while let Some(u) = queue.pop_front() {
        for &v in &succs[u] {
            if v < bcount && !reachable[v] {
                reachable[v] = true;
                queue.push_back(v);
            }
        }
    }
    let all_ones = vec![!0u64; words];
    let mut dom: Vec<Vec<u64>> = vec![all_ones; bcount];
    dom[0] = vec![0u64; words];
    dom[0][0] = 1u64;
    let mut tmp = vec![0u64; words];
    loop {
        let mut changed = false;
        for b in 1..bcount {
            if !reachable[b] {
                continue;
            }
            let mut first = true;
            for &pr in &preds[b] {
                if !reachable[pr] {
                    continue;
                }
                if first {
                    tmp.copy_from_slice(&dom[pr]);
                    first = false;
                } else {
                    for (tw, &pw) in tmp.iter_mut().zip(&dom[pr]) {
                        *tw &= pw;
                    }
                }
            }
            if first {
                tmp.fill(0);
            }
            tmp[b / 64] |= 1u64 << (b % 64);
            if tmp != dom[b] {
                dom[b].copy_from_slice(&tmp);
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    dom
}

#[inline]
fn strictly_dominates(dom: &[Vec<u64>], a: usize, b: usize) -> bool {
    a != b && b < dom.len() && ((dom[b][a / 64] >> (a % 64)) & 1) != 0
}

impl FunctionAliasFacts {
    pub fn analyze(function: &Function) -> Self {
        let n = function.kinds.len();
        let is_non_copy: Vec<bool> = function.kinds.iter().map(|k| !k.is_copy_value()).collect();
        if !is_non_copy.iter().any(|&b| b) {
            return Self {
                param_aliased: vec![false; n],
                alias_roots: vec![Vec::new(); n],
                field_origin: vec![None; n],
                elidable_read_source: vec![None; n],
                elidable_read_sources: vec![Vec::new(); n],
                self_aliased: vec![false; n],
                disjoint_field_extractions: HashSet::new(),
            };
        }
        let mut param_aliased = vec![false; n];
        let mut alias_roots: Vec<Vec<Reg>> = vec![Vec::new(); n];
        let mut field_origin = vec![None; n];
        let mut elidable_read_source = vec![None; n];
        let mut elidable_read_sources: Vec<Vec<Reg>> = vec![Vec::new(); n];
        let mut self_aliased = vec![false; n];

        let is_async_segment = function.name.starts_with("__cel_owned_async__segment");
        for (idx, &param_reg) in function.parameters.iter().enumerate() {
            if !is_async_segment
                && param_reg.0 < n
                && is_non_copy[param_reg.0]
                && function.is_param_borrowed(idx)
            {
                param_aliased[param_reg.0] = true;
            }
        }

        let bcount = function.blocks.len();
        let mut def_block: Vec<Option<usize>> = vec![None; n];
        let mut succs: Vec<Vec<usize>> = vec![Vec::new(); bcount];
        let mut block_non_copy_phis: Vec<Vec<(Reg, Vec<Reg>)>> = vec![Vec::new(); bcount];
        let mut has_non_copy_phi = false;

        for (b_idx, block) in function.blocks.iter().enumerate() {
            for op in &block.operations {
                for d in nested::defined_register_iter(op) {
                    if d.0 < n {
                        def_block[d.0] = Some(b_idx);
                    }
                }
                match op {
                    Op::Field {
                        dest,
                        source,
                        index,
                    } if dest.0 < n => {
                        field_origin[dest.0] = Some((*source, *index));
                    }
                    Op::Index { dest, source, .. }
                    | Op::MapGet { dest, source, .. }
                    | Op::Clone { dest, source }
                    | Op::VecClone { dest, source }
                    | Op::TextClone { dest, source }
                        if dest.0 < n
                            && source.0 < n
                            && is_non_copy[dest.0]
                            && is_non_copy[source.0] =>
                    {
                        elidable_read_source[dest.0] = Some(*source);
                        push_unique(&mut elidable_read_sources[dest.0], *source);
                    }
                    Op::Phi { dest, sources } if dest.0 < n && is_non_copy[dest.0] => {
                        has_non_copy_phi = true;
                        let srcs: Vec<Reg> = sources
                            .iter()
                            .map(|&(_, s)| s)
                            .filter(|s| s.0 < n && is_non_copy[s.0])
                            .collect();
                        block_non_copy_phis[b_idx].push((*dest, srcs));
                    }
                    _ => {}
                }
            }
            if let Some(exit) = &block.exit {
                match exit {
                    Exit::Jump(t) => {
                        if t.0 < bcount {
                            succs[b_idx].push(t.0);
                        }
                    }
                    Exit::Branch { yes, no, .. } => {
                        if yes.0 < bcount {
                            succs[b_idx].push(yes.0);
                        }
                        if no.0 < bcount && no.0 != yes.0 {
                            succs[b_idx].push(no.0);
                        }
                    }
                    Exit::Return(_)
                    | Exit::ReturnCaptured { .. }
                    | Exit::ReturnUnit
                    | Exit::Trap => {}
                }
            }
            if let Some(ft) = block.fault_target {
                if ft.0 < bcount && !succs[b_idx].contains(&ft.0) {
                    succs[b_idx].push(ft.0);
                }
            }
        }

        let dom = if has_non_copy_phi {
            compute_dominators(bcount, &succs)
        } else {
            Vec::new()
        };
        let live_in_opt = if has_non_copy_phi {
            compute_non_copy_liveness(function).map(|(li, _)| li)
        } else {
            None
        };

        // Fixed-point propagation across all 44 `celc_mir::nested::Op` variants.
        // Intentionally written WITHOUT a wildcard `_ =>` arm so `rustc` forces explicit
        // classification whenever a new `Op` variant is added to Typed MIR.
        loop {
            let mut changed = false;
            for (b_idx, block) in function.blocks.iter().enumerate() {
                for op in &block.operations {
                    match op {
                        // 1. Operations with no register destination.
                        Op::CallUnit { .. } => {}

                        // 2a. Elidable read/clone hops: do not share handles when un-elided,
                        //     but track transitive `elidable_read_sources` for call-site refinement.
                        Op::Index { dest, source, .. }
                        | Op::MapGet { dest, source, .. }
                        | Op::Clone { dest, source }
                        | Op::VecClone { dest, source }
                        | Op::TextClone { dest, source } => {
                            if dest.0 < n && source.0 < n && is_non_copy[dest.0] && is_non_copy[source.0]
                            {
                                let inherited = elidable_read_sources[source.0].clone();
                                for r in inherited {
                                    if r != *dest && push_unique(&mut elidable_read_sources[dest.0], r)
                                    {
                                        changed = true;
                                    }
                                }
                            }
                        }

                        // 2b. Pure scalar/Copy-producing or freshly allocated independent container ops.
                        Op::Const { .. }
                        | Op::Len { .. }
                        | Op::Capacity { .. }
                        | Op::Test { .. }
                        | Op::Equal { .. }
                        | Op::Binary { .. }
                        | Op::Unary { .. }
                        | Op::TextQuery { .. }
                        | Op::MapNew { .. }
                        | Op::BinaryNew { .. }
                        | Op::VecNew { .. }
                        | Op::VecFrom { .. }
                        | Op::Slice { .. }
                        | Op::TextConcat { .. }
                        | Op::TextSplice { .. }
                        | Op::TextTruncate { .. }
                        | Op::BinaryPush { .. }
                        | Op::BinaryConcat { .. }
                        | Op::MapPut { .. }
                        | Op::MapRemove { .. }
                        | Op::VecPush { .. }
                        | Op::VecInsert { .. }
                        | Op::VecReserve { .. }
                        | Op::VecClear { .. }
                        | Op::VecExtend { .. }
                        | Op::VecTruncate { .. }
                        | Op::VecReverse { .. }
                        | Op::VecSwap { .. }
                        | Op::VecPop { .. }
                        | Op::VecRemove { .. }
                        | Op::WithIndex { .. }
                        | Op::Call { .. } => {}

                        // 3. Control-flow SSA join:
                        //    - Uniquely moved self-loop accumulators (`src` dead on entry to `b_idx`
                        //      and not shared with any `live_in[b_idx]` register or sibling `Phi` in
                        //      `b_idx`) omit `src` itself and drop body-dead roots strictly dominated
                        //      by `b_idx`, preserving `moved = 1` O(1) in-place loop updates.
                        //    - Branching/snapshot `Phi`s where `src`'s handle also survives via
                        //      `live_in[b_idx]` or a sibling `Phi` record `src` and retain shared
                        //      body roots so cross-variable aliasing is never lost.
                        Op::Phi { dest, sources } => {
                            if dest.0 < n && is_non_copy[dest.0] {
                                for &(_, src) in sources {
                                    if src.0 >= n || !is_non_copy[src.0] {
                                        continue;
                                    }
                                    if param_aliased[src.0] && !param_aliased[dest.0] {
                                        param_aliased[dest.0] = true;
                                        changed = true;
                                    }
                                    if self_aliased[src.0] && !self_aliased[dest.0] {
                                        self_aliased[dest.0] = true;
                                        changed = true;
                                    }
                                    let inherited_elidable = elidable_read_sources[src.0].clone();
                                    for er in inherited_elidable {
                                        if er != *dest
                                            && push_unique(&mut elidable_read_sources[dest.0], er)
                                        {
                                            changed = true;
                                        }
                                    }

                                    if src != *dest {
                                        let survives_live_in =
                                            live_in_opt.as_ref().is_none_or(|li| {
                                                li[b_idx].iter().any(|&lr| {
                                                    lr != *dest
                                                        && shares_handle_raw(
                                                            src,
                                                            lr,
                                                            &alias_roots,
                                                            &field_origin,
                                                            &self_aliased,
                                                        )
                                                })
                                            });
                                        let survives_sibling_phi =
                                            block_non_copy_phis[b_idx].iter().any(
                                                |(other_dest, other_srcs)| {
                                                    *other_dest != *dest
                                                        && other_srcs.iter().any(|&osrc| {
                                                            shares_handle_raw(
                                                                src,
                                                                osrc,
                                                                &alias_roots,
                                                                &field_origin,
                                                                &self_aliased,
                                                            )
                                                        })
                                                },
                                            );
                                        if (survives_live_in || survives_sibling_phi)
                                            && push_unique(&mut alias_roots[dest.0], src)
                                        {
                                            changed = true;
                                        }
                                    }

                                    let inherited = alias_roots[src.0].clone();
                                    for r in inherited {
                                        if r == *dest {
                                            continue;
                                        }
                                        if let (Some(db), Some(li)) =
                                            (def_block[r.0], live_in_opt.as_ref())
                                        {
                                            if strictly_dominates(&dom, b_idx, db) {
                                                let live_holds_r = li[b_idx].iter().any(|&lr| {
                                                    lr == r
                                                        || (lr.0 < alias_roots.len()
                                                            && alias_roots[lr.0].contains(&r))
                                                });
                                                let sibling_phi_holds_r =
                                                    block_non_copy_phis[b_idx].iter().any(
                                                        |(other_dest, other_srcs)| {
                                                            *other_dest != *dest
                                                                && other_srcs.iter().any(|&osrc| {
                                                                    osrc == r
                                                                        || (osrc.0
                                                                            < alias_roots.len()
                                                                            && alias_roots[osrc.0]
                                                                                .contains(&r))
                                                                })
                                                        },
                                                    );
                                                if !live_holds_r && !sibling_phi_holds_r {
                                                    continue;
                                                }
                                            }
                                        }
                                        if push_unique(&mut alias_roots[dest.0], r) {
                                            changed = true;
                                        }
                                    }
                                }
                            }
                        }

                        // 4. Slot-copying aggregate projection, construction, and partial field update.
                        Op::Field { dest, source, .. } | Op::Extract { dest, source, .. } => {
                            if dest.0 < n && source.0 < n && is_non_copy[dest.0] {
                                changed |= extend_roots_from_operand(
                                    *dest,
                                    *source,
                                    &is_non_copy,
                                    &mut param_aliased,
                                    &mut alias_roots,
                                );
                                if self_aliased[source.0] && !self_aliased[dest.0] {
                                    self_aliased[dest.0] = true;
                                    changed = true;
                                }
                                let inherited_elidable = elidable_read_sources[source.0].clone();
                                for er in inherited_elidable {
                                    if er != *dest
                                        && push_unique(&mut elidable_read_sources[dest.0], er)
                                    {
                                        changed = true;
                                    }
                                }
                            }
                        }
                        Op::WithField {
                            dest,
                            source,
                            index,
                            value,
                        } => {
                            if dest.0 < n && is_non_copy[dest.0] {
                                if !self_aliased[dest.0] {
                                    let child_self = (source.0 < n && self_aliased[source.0])
                                        || (value.0 < n && self_aliased[value.0]);
                                    let cross_field = source.0 < n
                                        && value.0 < n
                                        && is_non_copy[value.0]
                                        && field_origin[value.0] != Some((*source, *index))
                                        && shares_handle_raw(
                                            *value,
                                            *source,
                                            &alias_roots,
                                            &field_origin,
                                            &self_aliased,
                                        );
                                    if child_self || cross_field {
                                        self_aliased[dest.0] = true;
                                        changed = true;
                                    }
                                }
                                if source.0 < n {
                                    changed |= extend_roots_from_operand(
                                        *dest,
                                        *source,
                                        &is_non_copy,
                                        &mut param_aliased,
                                        &mut alias_roots,
                                    );
                                }
                                if value.0 < n {
                                    changed |= extend_roots_from_operand(
                                        *dest,
                                        *value,
                                        &is_non_copy,
                                        &mut param_aliased,
                                        &mut alias_roots,
                                    );
                                }
                            }
                        }
                        Op::Record { dest, fields }
                        | Op::Array {
                            dest,
                            elements: fields,
                        } => {
                            if dest.0 < n && is_non_copy[dest.0] {
                                if !self_aliased[dest.0] {
                                    let child_self =
                                        fields.iter().any(|f| f.0 < n && self_aliased[f.0]);
                                    let pair_overlap = !child_self
                                        && fields.iter().enumerate().any(|(i, &fi)| {
                                            fi.0 < n
                                                && is_non_copy[fi.0]
                                                && fields[i + 1..].iter().any(|&fj| {
                                                    fj.0 < n
                                                        && is_non_copy[fj.0]
                                                        && shares_handle_raw(
                                                            fi,
                                                            fj,
                                                            &alias_roots,
                                                            &field_origin,
                                                            &self_aliased,
                                                        )
                                                })
                                        });
                                    if child_self || pair_overlap {
                                        self_aliased[dest.0] = true;
                                        changed = true;
                                    }
                                }
                                for &f in fields {
                                    if f.0 < n {
                                        changed |= extend_roots_from_operand(
                                            *dest,
                                            f,
                                            &is_non_copy,
                                            &mut param_aliased,
                                            &mut alias_roots,
                                        );
                                    }
                                }
                            }
                        }
                        Op::Make {
                            dest,
                            payload: Some(p),
                            ..
                        } => {
                            if dest.0 < n && p.0 < n && is_non_copy[dest.0] {
                                changed |= extend_roots_from_operand(
                                    *dest,
                                    *p,
                                    &is_non_copy,
                                    &mut param_aliased,
                                    &mut alias_roots,
                                );
                                if self_aliased[p.0] && !self_aliased[dest.0] {
                                    self_aliased[dest.0] = true;
                                    changed = true;
                                }
                            }
                        }
                        Op::Make { payload: None, .. } => {}
                    }
                }
            }
            if !changed {
                break;
            }
        }

        let mut field_sites: Vec<(Reg, Reg, usize, usize, usize)> = Vec::new();
        for (b_idx, block) in function.blocks.iter().enumerate() {
            for (op_idx, op) in block.operations.iter().enumerate() {
                if let Op::Field {
                    dest,
                    source,
                    index,
                } = op
                {
                    if source.0 < n && is_non_copy[source.0] && dest.0 < n && is_non_copy[dest.0] {
                        field_sites.push((*dest, *source, *index, b_idx, op_idx));
                    }
                }
            }
        }

        let mut disjoint_field_extractions = HashSet::new();
        if !field_sites.is_empty() {
            let mut block_whole_uses: Vec<HashSet<Reg>> = vec![HashSet::new(); bcount];
            let mut block_field_uses: Vec<HashSet<(Reg, usize)>> = vec![HashSet::new(); bcount];

            for (b_idx, block) in function.blocks.iter().enumerate() {
                for op in &block.operations {
                    if let Op::Field { source, index, .. } = op {
                        if source.0 < n && is_non_copy[source.0] {
                            block_field_uses[b_idx].insert((*source, *index));
                        }
                    } else {
                        for r in nested::operand_iter(op) {
                            if r.0 < n && is_non_copy[r.0] {
                                block_whole_uses[b_idx].insert(r);
                            }
                        }
                    }
                }
                if let Some(exit) = &block.exit {
                    match exit {
                        Exit::Return(r) => {
                            if r.0 < n && is_non_copy[r.0] {
                                block_whole_uses[b_idx].insert(*r);
                            }
                        }
                        Exit::ReturnCaptured { reply, values } => {
                            for r in reply.iter().chain(values) {
                                if r.0 < n && is_non_copy[r.0] {
                                    block_whole_uses[b_idx].insert(*r);
                                }
                            }
                        }
                        Exit::Jump(_) | Exit::Branch { .. } | Exit::ReturnUnit | Exit::Trap => {}
                    }
                }
            }

            for (dest, parent, f_idx, use_b, use_op) in field_sites {
                // 1. Check remaining operations and exit in `use_b` after `use_op`.
                let block = &function.blocks[use_b];
                let mut conflict = false;
                for op in &block.operations[use_op + 1..] {
                    if let Op::Field { source, index, .. } = op {
                        if *source == parent && *index == f_idx {
                            conflict = true;
                            break;
                        }
                    } else if nested::operand_iter(op).any(|r| r == parent) {
                        conflict = true;
                        break;
                    }
                }
                if !conflict {
                    if let Some(exit) = &block.exit {
                        match exit {
                            Exit::Return(r) if *r == parent => conflict = true,
                            Exit::ReturnCaptured { reply, values }
                                if reply.iter().chain(values).any(|&r| r == parent) =>
                            {
                                conflict = true;
                            }
                            _ => {}
                        }
                    }
                }
                if conflict {
                    continue;
                }

                // 2. DFS forward successor blocks without crossing `def_block[parent]`
                //    (unless `parent` is read by an `Op::Phi` in `def_block[parent]`).
                let p_def = def_block[parent.0];
                let mut visited = vec![false; bcount];
                let mut stack: Vec<usize> = succs[use_b].clone();
                while let Some(cur) = stack.pop() {
                    if p_def == Some(cur) {
                        let phi_reads_parent = function.blocks[cur].operations.iter().any(|op| {
                            matches!(op, Op::Phi { sources, .. } if sources.iter().any(|&(_, s)| s == parent))
                        });
                        if phi_reads_parent {
                            conflict = true;
                            break;
                        }
                        continue;
                    }
                    if visited[cur] {
                        continue;
                    }
                    visited[cur] = true;
                    if block_whole_uses[cur].contains(&parent)
                        || block_field_uses[cur].contains(&(parent, f_idx))
                    {
                        conflict = true;
                        break;
                    }
                    for &nxt in &succs[cur] {
                        stack.push(nxt);
                    }
                }
                if !conflict {
                    disjoint_field_extractions.insert(dest);
                }
            }
        }

        Self {
            param_aliased,
            alias_roots,
            field_origin,
            elidable_read_source,
            elidable_read_sources,
            self_aliased,
            disjoint_field_extractions,
        }
    }

    /// Direct top-down field index path `[outer_idx, ..., inner_idx]` from `ancestor` to `reg`
    /// if `reg` is derived from `ancestor` purely by a chain of `Op::Field` projections.
    #[cfg(test)]
    fn field_path_from(&self, reg: Reg, ancestor: Reg) -> Option<Vec<usize>> {
        field_path_from_slice(reg, ancestor, &self.field_origin)
    }

    /// True iff non-Copy registers `a` and `b` may share an underlying `u64` Arena handle.
    ///
    /// Catches ancestor-descendant pairs (`x` vs `x.s`, `b` vs `BoxBin { b }`) as well as
    /// duplicate projections of the same field (`t1 = x.s` vs `t2 = x.s` after `x` dies),
    /// while proving disjointness for distinct fields of a non-self-aliased struct
    /// (`a = p.0` vs `b = p.1`).
    pub fn may_share_handle(&self, a: Reg, b: Reg) -> bool {
        shares_handle_raw(a, b, &self.alias_roots, &self.field_origin, &self.self_aliased)
    }

    /// True iff `ancestor` is a strictly enclosing non-self-aliased struct/tuple of `source`
    /// (via a pure `Op::Field` chain) such that on all forward CFG paths after extracting
    /// each link `cursor = Field(parent, f_idx)` up to `parent`'s redefinition block, `parent`
    /// is never used as a whole value and field `f_idx` is never extracted from `parent` again.
    ///
    /// Under these invariants (together with single-owner non-self-aliased struct values enforced
    /// at `Op::Record` / `Op::WithField` / call boundaries), `ancestor` being live after an
    /// operation on `source` only keeps disjoint sibling fields alive and can never observe
    /// or alias `source`'s handle again.
    pub fn is_safe_disjoint_ancestor(&self, source: Reg, ancestor: Reg) -> bool {
        if source == ancestor
            || ancestor.0 >= self.self_aliased.len()
            || self.self_aliased[ancestor.0]
        {
            return false;
        }
        let mut cursor = source;
        for _ in 0..32 {
            if !self.disjoint_field_extractions.contains(&cursor) {
                return false;
            }
            let Some((parent, _)) = self.field_origin.get(cursor.0).copied().flatten() else {
                return false;
            };
            if parent.0 < self.self_aliased.len() && self.self_aliased[parent.0] {
                return false;
            }
            if parent == ancestor {
                return true;
            }
            cursor = parent;
        }
        false
    }

    /// True iff `dest = Clone/VecClone/TextClone(source)` can be safely replaced by `source`
    /// without creating shared handle aliasing with any caller frame, live aggregate root,
    /// or surviving projection of the same handle.
    pub fn can_elide_clone(&self, source: Reg, live_after: &HashSet<Reg>) -> bool {
        if source.0 >= self.param_aliased.len()
            || self.param_aliased[source.0]
            || live_after.contains(&source)
        {
            return false;
        }
        !live_after.iter().any(|&other| {
            other != source
                && !self.is_safe_disjoint_ancestor(source, other)
                && self.may_share_handle(source, other)
        })
    }

    /// True iff `source` uniquely owns its Arena buffer at an updating operation, accounting for
    /// `Field -> Mutate -> WithField` overwrite chains recorded in `pending_with_field`.
    pub fn can_mutate_in_place(
        &self,
        source: Reg,
        live_after: &HashSet<Reg>,
        pending_with_field: &HashMap<Reg, usize>,
    ) -> bool {
        if source.0 >= self.param_aliased.len()
            || self.param_aliased[source.0]
            || live_after.contains(&source)
        {
            return false;
        }

        let mut overwrite_chain: Vec<Reg> = Vec::new();
        let mut cursor = source;
        while let Some((parent, f_idx)) = self.field_origin.get(cursor.0).copied().flatten() {
            if pending_with_field.get(&parent) == Some(&f_idx) && !overwrite_chain.contains(&parent)
            {
                overwrite_chain.push(parent);
                cursor = parent;
            } else {
                break;
            }
        }

        for &other in live_after {
            if other == source
                || overwrite_chain.contains(&other)
                || self.is_safe_disjoint_ancestor(source, other)
            {
                continue;
            }
            if self.may_share_handle(source, other) {
                return false;
            }
            if overwrite_chain
                .iter()
                .any(|&chain_root| self.may_share_handle(chain_root, other))
            {
                return false;
            }
        }

        true
    }
}

fn compute_non_copy_live_out(function: &Function) -> Option<Vec<HashSet<Reg>>> {
    compute_non_copy_liveness(function).map(|(_, out)| out)
}

type NonCopyLiveness = (Vec<HashSet<Reg>>, Vec<HashSet<Reg>>);

fn compute_non_copy_liveness(function: &Function) -> Option<NonCopyLiveness> {
    let count = function.blocks.len();
    if count == 0 {
        return Some((Vec::new(), Vec::new()));
    }
    let is_tracked = |r: Reg| r.0 < function.kinds.len() && !function.kinds[r.0].is_copy_value();
    let mut defs: Vec<HashSet<Reg>> = vec![HashSet::new(); count];
    let mut uses: Vec<HashSet<Reg>> = vec![HashSet::new(); count];
    let mut succs: Vec<Vec<usize>> = vec![Vec::new(); count];
    let mut phi_edge_uses: HashMap<(usize, usize), Vec<Reg>> = HashMap::new();

    for (idx, block) in function.blocks.iter().enumerate() {
        for op in &block.operations {
            if let Op::Phi { sources, .. } = op {
                for &(pred, src) in sources {
                    if is_tracked(src) {
                        phi_edge_uses.entry((pred.0, idx)).or_default().push(src);
                    }
                }
            } else {
                for r in nested::operand_iter(op) {
                    if is_tracked(r) && !defs[idx].contains(&r) {
                        uses[idx].insert(r);
                    }
                }
            }
            for d in nested::defined_register_iter(op) {
                if is_tracked(d) {
                    defs[idx].insert(d);
                }
            }
        }
        if let Some(exit) = &block.exit {
            match exit {
                Exit::Jump(t) => succs[idx].push(t.0),
                Exit::Branch { yes, no, .. } => {
                    succs[idx].push(yes.0);
                    if no.0 != yes.0 {
                        succs[idx].push(no.0);
                    }
                }
                Exit::Return(r) if is_tracked(*r) => {
                    if !defs[idx].contains(r) {
                        uses[idx].insert(*r);
                    }
                }
                Exit::ReturnCaptured { reply, values } => {
                    for r in reply.iter().chain(values).copied().filter(|r| is_tracked(*r)) {
                        if !defs[idx].contains(&r) {
                            uses[idx].insert(r);
                        }
                    }
                }
                _ => {}
            }
        }
        if let Some(ft) = block.fault_target {
            if !succs[idx].contains(&ft.0) {
                succs[idx].push(ft.0);
            }
        }
    }

    let mut live_in: Vec<HashSet<Reg>> = vec![HashSet::new(); count];
    let mut live_out: Vec<HashSet<Reg>> = vec![HashSet::new(); count];
    let mut work = 0usize;
    loop {
        let mut changed = false;
        for idx in (0..count).rev() {
            let mut out = HashSet::new();
            for &s in &succs[idx] {
                if s < count {
                    out.extend(live_in[s].iter().copied());
                }
                if let Some(edge_regs) = phi_edge_uses.get(&(idx, s)) {
                    out.extend(edge_regs.iter().copied());
                }
            }
            let mut entry = uses[idx].clone();
            entry.extend(out.iter().copied().filter(|r| !defs[idx].contains(r)));
            work = work.saturating_add(1 + entry.len() + out.len());
            if work > 4_194_304 {
                return None;
            }
            if entry != live_in[idx] || out != live_out[idx] {
                live_in[idx] = entry;
                live_out[idx] = out;
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    Some((live_in, live_out))
}

/// Refine each function's `borrowed_params` bitmask using whole-program call-site liveness.
///
/// `ast_readonly` provides the sound upper bound from `celc_ownership::infer_readonly_params`:
/// any parameter with `ast_readonly == false` is guaranteed moved/cloned by callers and stays `false`.
/// For candidate `ast_readonly == true` parameters, if `callee` has `>= 1` call sites in `functions`
/// and at EVERY call site the passed argument is dead afterwards, unaliased, non-duplicated, and
/// not extracted from a live container/struct (e.g. `s = append(s, piece)` in a loop), that slot
/// is refined to `borrowed_params = false` so `callee` retains `moved = 1` in-place buffer reuse.
pub fn refine_borrowed_params_interprocedural(functions: &mut [Function]) {
    if functions.is_empty() {
        return;
    }
    let fn_count = functions.len();
    let name_to_idx: HashMap<String, usize> = functions
        .iter()
        .enumerate()
        .map(|(i, f)| (f.name.clone(), i))
        .collect();

    let ast_upper: Vec<Vec<bool>> = functions
        .iter()
        .map(|f| {
            if f.recoverable || !f.captures.is_empty() {
                vec![false; f.parameters.len()]
            } else {
                (0..f.parameters.len())
                    .map(|i| {
                        let reg = f.parameters[i];
                        reg.0 < f.kinds.len()
                            && !f.kinds[reg.0].is_copy_value()
                            && f.borrowed_params.get(i).copied().unwrap_or(false)
                    })
                    .collect()
            }
        })
        .collect();

    let mut current: Vec<Vec<bool>> = (0..fn_count)
        .map(|i| vec![false; functions[i].parameters.len()])
        .collect();

    for (i, f) in functions.iter_mut().enumerate() {
        f.borrowed_params = current[i].clone();
    }

    let has_any_candidate: Vec<bool> = ast_upper
        .iter()
        .map(|v| v.iter().any(|&b| b))
        .collect();
    if !has_any_candidate.iter().any(|&b| b) {
        return;
    }

    let caller_candidates: Vec<Vec<usize>> = functions
        .iter()
        .map(|caller| {
            let mut cids = Vec::new();
            for block in &caller.blocks {
                for op in &block.operations {
                    if let Op::Call { name, .. } | Op::CallUnit { name, .. } = op {
                        if let Some(&cid) = name_to_idx.get(name.as_str()) {
                            if has_any_candidate[cid] && !cids.contains(&cid) {
                                cids.push(cid);
                            }
                        }
                    }
                }
            }
            cids
        })
        .collect();

    let live_outs: Vec<Option<Vec<HashSet<Reg>>>> = functions
        .iter()
        .enumerate()
        .map(|(idx, f)| {
            if caller_candidates[idx].is_empty() {
                None
            } else {
                compute_non_copy_live_out(f)
            }
        })
        .collect();

    loop {
        let mut changed = false;

        for (caller_idx, caller) in functions.iter().enumerate() {
            let cids = &caller_candidates[caller_idx];
            if cids.is_empty()
                || !cids.iter().any(|&cid| {
                    (0..current[cid].len()).any(|k| ast_upper[cid][k] && !current[cid][k])
                })
            {
                continue;
            }
            let Some(live_out) = &live_outs[caller_idx] else {
                for block in &caller.blocks {
                    for op in &block.operations {
                        if let Op::Call { name, args, .. } | Op::CallUnit { name, args } = op {
                            if let Some(&cid) = name_to_idx.get(name) {
                                for k in 0..args.len().min(current[cid].len()) {
                                    if ast_upper[cid][k] && !current[cid][k] {
                                        current[cid][k] = true;
                                        changed = true;
                                    }
                                }
                            }
                        }
                    }
                }
                continue;
            };
            let facts = FunctionAliasFacts::analyze(caller);
            let is_tracked = |r: Reg| r.0 < caller.kinds.len() && !caller.kinds[r.0].is_copy_value();

            for (b_idx, block) in caller.blocks.iter().enumerate() {
                let mut live = live_out[b_idx].clone();
                if let Some(exit) = &block.exit {
                    match exit {
                        Exit::Return(r) if is_tracked(*r) => {
                            live.insert(*r);
                        }
                        Exit::ReturnCaptured { reply, values } => {
                            live.extend(
                                reply
                                    .iter()
                                    .chain(values)
                                    .copied()
                                    .filter(|r| is_tracked(*r)),
                            );
                        }
                        _ => {}
                    }
                }

                for op in block.operations.iter().rev() {
                    if matches!(op, Op::Phi { .. }) {
                        break;
                    }
                    for d in nested::defined_register_iter(op) {
                        live.remove(&d);
                    }

                    if let Op::Call { name, args, .. } | Op::CallUnit { name, args } = op {
                        if let Some(&cid) = name_to_idx.get(name) {
                            for (k, &arg) in args.iter().enumerate() {
                                if k >= current[cid].len() || !ast_upper[cid][k] || current[cid][k] {
                                    continue;
                                }
                                let arg_live = live.contains(&arg);
                                let arg_param_aliased =
                                    arg.0 < facts.param_aliased.len() && facts.param_aliased[arg.0];
                                let shares_with_live = live.iter().any(|&other| {
                                    other != arg
                                        && !facts.is_safe_disjoint_ancestor(arg, other)
                                        && facts.may_share_handle(arg, other)
                                });
                                let shares_with_other_arg =
                                    args.iter().enumerate().any(|(j, &oa)| {
                                        j != k && facts.may_share_handle(arg, oa)
                                    });
                                let elided_container_shared = arg.0
                                    < facts.elidable_read_sources.len()
                                    && facts.elidable_read_sources[arg.0].iter().any(|&src| {
                                        live.contains(&src)
                                            || (src.0 < facts.param_aliased.len()
                                                && facts.param_aliased[src.0])
                                            || live.iter().any(|&other| {
                                                other != src
                                                    && !facts.is_safe_disjoint_ancestor(src, other)
                                                    && facts.may_share_handle(src, other)
                                            })
                                            || args.iter().enumerate().any(|(j, &oa)| {
                                                j != k && facts.may_share_handle(src, oa)
                                            })
                                    });

                                if arg_live
                                    || arg_param_aliased
                                    || shares_with_live
                                    || shares_with_other_arg
                                    || elided_container_shared
                                {
                                    current[cid][k] = true;
                                    changed = true;
                                }
                            }
                        }
                    }

                    for u in nested::operand_iter(op) {
                        if is_tracked(u) {
                            live.insert(u);
                        }
                    }
                }
            }
        }

        if !changed {
            break;
        }
        for (i, f) in functions.iter_mut().enumerate() {
            f.borrowed_params = current[i].clone();
        }
    }
}

#[cfg(test)]
mod disjoint_field_tests {
    use super::*;
    use crate::nested::{BasicBlock, Block, Exit, Function, Op, Reg, Signature};
    use crate::sum_layout::{Value, ValueShape};

    fn make_player_shape() -> ValueShape {
        let map_shape =
            ValueShape::Map(Box::new(ValueShape::tuple([ValueShape::HeapText, ValueShape::U64])));
        let vec_shape = ValueShape::Vector(Box::new(ValueShape::U64));
        ValueShape::Struct {
            name: "Player".into(),
            fields: vec![
                ("skills".into(), map_shape),
                ("bag".into(), vec_shape),
                ("name".into(), ValueShape::HeapText),
            ],
        }
    }

    #[test]
    fn partial_move_disjoint_fields_allows_in_place_mutation() {
        let player = make_player_shape();
        let map_s =
            ValueShape::Map(Box::new(ValueShape::tuple([ValueShape::HeapText, ValueShape::U64])));
        let vec_s = ValueShape::Vector(Box::new(ValueShape::U64));
        let func = Function {
            name: "step".into(),
            signature: Signature {
                parameters: vec![player.clone(), ValueShape::HeapText],
                result: Some(player.clone()),
            },
            parameters: vec![Reg(0), Reg(1)],
            kinds: vec![
                player.clone(),
                ValueShape::HeapText,
                map_s.clone(),
                ValueShape::U64,
                map_s,
                vec_s,
                ValueShape::HeapText,
                player,
            ],
            blocks: vec![BasicBlock {
                operations: vec![
                    Op::Field {
                        dest: Reg(2),
                        source: Reg(0),
                        index: 0,
                    },
                    Op::Const {
                        dest: Reg(3),
                        value: Value::U64(1),
                    },
                    Op::MapPut {
                        dest: Reg(4),
                        source: Reg(2),
                        key: Reg(1),
                        value: Reg(3),
                    },
                    Op::Field {
                        dest: Reg(5),
                        source: Reg(0),
                        index: 1,
                    },
                    Op::Field {
                        dest: Reg(6),
                        source: Reg(0),
                        index: 2,
                    },
                    Op::Record {
                        dest: Reg(7),
                        fields: vec![Reg(4), Reg(5), Reg(6)],
                    },
                ],
                exit: Some(Exit::Return(Reg(7))), fault_target: None,
            }],
            captures: vec![],
            recoverable: false,
            file: None,
            locations: vec![],
            const_tables: vec![],
            borrowed_params: vec![false, false],
        };
        let facts = FunctionAliasFacts::analyze(&func);
        assert!(facts.field_path_from(Reg(2), Reg(0)).is_some());
        let mut live_after = HashSet::new();
        live_after.insert(Reg(0));
        assert!(
            facts.can_mutate_in_place(Reg(2), &live_after, &HashMap::new()),
            "partial-moved field 0 must stay mutable in place when parent only reads disjoint fields"
        );
    }

    #[test]
    fn whole_struct_return_still_blocks_field_in_place_mutation() {
        let player = make_player_shape();
        let map_s =
            ValueShape::Map(Box::new(ValueShape::tuple([ValueShape::HeapText, ValueShape::U64])));
        let func = Function {
            name: "vuln1_return_parent".into(),
            signature: Signature {
                parameters: vec![player.clone(), ValueShape::HeapText],
                result: Some(player.clone()),
            },
            parameters: vec![Reg(0), Reg(1)],
            kinds: vec![
                player,
                ValueShape::HeapText,
                map_s.clone(),
                ValueShape::U64,
                map_s,
            ],
            blocks: vec![BasicBlock {
                operations: vec![
                    Op::Field {
                        dest: Reg(2),
                        source: Reg(0),
                        index: 0,
                    },
                    Op::Const {
                        dest: Reg(3),
                        value: Value::U64(1),
                    },
                    Op::MapPut {
                        dest: Reg(4),
                        source: Reg(2),
                        key: Reg(1),
                        value: Reg(3),
                    },
                ],
                exit: Some(Exit::Return(Reg(0))), fault_target: None,
            }],
            captures: vec![],
            recoverable: false,
            file: None,
            locations: vec![],
            const_tables: vec![],
            borrowed_params: vec![false, false],
        };
        let facts = FunctionAliasFacts::analyze(&func);
        let mut live_after = HashSet::new();
        live_after.insert(Reg(0));
        assert!(
            !facts.can_mutate_in_place(Reg(2), &live_after, &HashMap::new()),
            "whole-struct return must block in-place mutation of projected field"
        );
    }

    #[test]
    fn duplicate_same_field_read_still_blocks_in_place_mutation() {
        let player = make_player_shape();
        let map_s =
            ValueShape::Map(Box::new(ValueShape::tuple([ValueShape::HeapText, ValueShape::U64])));
        let func = Function {
            name: "dup_field_read".into(),
            signature: Signature {
                parameters: vec![player.clone(), ValueShape::HeapText],
                result: Some(map_s.clone()),
            },
            parameters: vec![Reg(0), Reg(1)],
            kinds: vec![
                player,
                ValueShape::HeapText,
                map_s.clone(),
                ValueShape::U64,
                map_s.clone(),
                map_s,
            ],
            blocks: vec![BasicBlock {
                operations: vec![
                    Op::Field {
                        dest: Reg(2),
                        source: Reg(0),
                        index: 0,
                    },
                    Op::Const {
                        dest: Reg(3),
                        value: Value::U64(1),
                    },
                    Op::MapPut {
                        dest: Reg(4),
                        source: Reg(2),
                        key: Reg(1),
                        value: Reg(3),
                    },
                    Op::Field {
                        dest: Reg(5),
                        source: Reg(0),
                        index: 0,
                    },
                ],
                exit: Some(Exit::Return(Reg(5))), fault_target: None,
            }],
            captures: vec![],
            recoverable: false,
            file: None,
            locations: vec![],
            const_tables: vec![],
            borrowed_params: vec![false, false],
        };
        let facts = FunctionAliasFacts::analyze(&func);
        let mut live_after = HashSet::new();
        live_after.insert(Reg(0));
        assert!(
            !facts.can_mutate_in_place(Reg(2), &live_after, &HashMap::new()),
            "second Op::Field on same field index must block in-place mutation"
        );
    }

    #[test]
    fn loop_invariant_parent_field_read_blocks_in_place_mutation() {
        let player = make_player_shape();
        let map_s =
            ValueShape::Map(Box::new(ValueShape::tuple([ValueShape::HeapText, ValueShape::U64])));
        let func = Function {
            name: "loop_field_read".into(),
            signature: Signature {
                parameters: vec![player.clone(), ValueShape::HeapText, ValueShape::Bool],
                result: Some(ValueShape::U64),
            },
            parameters: vec![Reg(0), Reg(1), Reg(2)],
            kinds: vec![
                player,
                ValueShape::HeapText,
                ValueShape::Bool,
                map_s.clone(),
                ValueShape::U64,
                map_s,
            ],
            blocks: vec![
                BasicBlock {
                    operations: vec![],
                    exit: Some(Exit::Jump(Block(1))), fault_target: None,
                },
                BasicBlock {
                    operations: vec![
                        Op::Field {
                            dest: Reg(3),
                            source: Reg(0),
                            index: 0,
                        },
                        Op::Const {
                            dest: Reg(4),
                            value: Value::U64(1),
                        },
                        Op::MapPut {
                            dest: Reg(5),
                            source: Reg(3),
                            key: Reg(1),
                            value: Reg(4),
                        },
                    ],
                    exit: Some(Exit::Branch {
                        condition: Reg(2),
                        yes: Block(1),
                        no: Block(2),
                    }), fault_target: None,
                },
                BasicBlock {
                    operations: vec![],
                    exit: Some(Exit::Return(Reg(4))), fault_target: None,
                },
            ],
            captures: vec![],
            recoverable: false,
            file: None,
            locations: vec![],
            const_tables: vec![],
            borrowed_params: vec![false, false, false],
        };
        let facts = FunctionAliasFacts::analyze(&func);
        let mut live_after = HashSet::new();
        live_after.insert(Reg(0));
        assert!(
            !facts.can_mutate_in_place(Reg(3), &live_after, &HashMap::new()),
            "loop-invariant parent field extraction must block in-place mutation"
        );
    }

    #[test]
    fn loop_carried_sibling_phis_sharing_body_root_block_in_place_mutation() {
        // Regression test for P0-MIR-1: body-defined `r = VecNew` stored into BOTH loop-carried
        // `p = Phi(init_p, r)` and `q = Phi(init_q, Record([r]))` (with `r` dead as an SSA reg
        // at header `B1`) must NOT drop `r`, preventing `VecPush(p)` from corrupting `q.0`.
        let vec_s = ValueShape::Vector(Box::new(ValueShape::I64));
        let box_s = ValueShape::Struct {
            name: "BoxVec".into(),
            fields: vec![("v".into(), vec_s.clone())],
        };
        let func = Function {
            name: "sibling_phi_body_root".into(),
            signature: Signature {
                parameters: vec![ValueShape::Bool],
                result: Some(box_s.clone()),
            },
            parameters: vec![Reg(0)],
            kinds: vec![
                ValueShape::Bool, // 0: cond
                ValueShape::U64,  // 1: cap
                vec_s.clone(),    // 2: init_p
                vec_s.clone(),    // 3: init_qv
                box_s.clone(),    // 4: init_q
                vec_s.clone(),    // 5: p = Phi
                box_s.clone(),    // 6: q = Phi
                ValueShape::I64,  // 7: one
                vec_s.clone(),    // 8: p2 = VecPush(p, 1)
                vec_s,            // 9: r = VecNew (body-local!)
                box_s,            // 10: s = Record([r])
            ],
            blocks: vec![
                BasicBlock {
                    operations: vec![
                        Op::Const {
                            dest: Reg(1),
                            value: Value::U64(4),
                        },
                        Op::VecNew {
                            dest: Reg(2),
                            capacity: Reg(1),
                        },
                        Op::VecNew {
                            dest: Reg(3),
                            capacity: Reg(1),
                        },
                        Op::Record {
                            dest: Reg(4),
                            fields: vec![Reg(3)],
                        },
                    ],
                    exit: Some(Exit::Jump(Block(1))), fault_target: None,
                },
                BasicBlock {
                    operations: vec![
                        Op::Phi {
                            dest: Reg(5),
                            sources: vec![(Block(0), Reg(2)), (Block(2), Reg(9))],
                        },
                        Op::Phi {
                            dest: Reg(6),
                            sources: vec![(Block(0), Reg(4)), (Block(2), Reg(10))],
                        },
                    ],
                    exit: Some(Exit::Branch {
                        condition: Reg(0),
                        yes: Block(2),
                        no: Block(3),
                    }), fault_target: None,
                },
                BasicBlock {
                    operations: vec![
                        Op::Const {
                            dest: Reg(7),
                            value: Value::I64(1),
                        },
                        Op::VecPush {
                            dest: Reg(8),
                            source: Reg(5),
                            value: Reg(7),
                        },
                        Op::VecNew {
                            dest: Reg(9),
                            capacity: Reg(1),
                        },
                        Op::Record {
                            dest: Reg(10),
                            fields: vec![Reg(9)],
                        },
                    ],
                    exit: Some(Exit::Jump(Block(1))), fault_target: None,
                },
                BasicBlock {
                    operations: vec![],
                    exit: Some(Exit::Return(Reg(6))), fault_target: None,
                },
            ],
            captures: vec![],
            recoverable: false,
            file: None,
            locations: vec![],
            const_tables: vec![],
            borrowed_params: vec![false],
        };
        let facts = FunctionAliasFacts::analyze(&func);
        assert!(
            facts.may_share_handle(Reg(5), Reg(6)),
            "sibling loop Phis carrying the same body-allocated handle must witness aliasing"
        );
        let mut live_after = HashSet::new();
        live_after.insert(Reg(6));
        assert!(
            !facts.can_mutate_in_place(Reg(5), &live_after, &HashMap::new()),
            "mutating p while q wraps the same loop-carried handle must be blocked"
        );
    }

    #[test]
    fn conditional_phi_snapshot_blocks_in_place_mutation_of_live_accumulator() {
        // Regression test for P0-MIR-2: `prev2 = Phi((B1, prev0), (B2, acc0))` while `acc0`
        // remains live after the join (`VecPush(acc0, 1)`) must record `acc0` in `alias_roots[prev2]`.
        let vec_s = ValueShape::Vector(Box::new(ValueShape::I64));
        let func = Function {
            name: "diamond_snapshot_phi".into(),
            signature: Signature {
                parameters: vec![ValueShape::Bool],
                result: Some(vec_s.clone()),
            },
            parameters: vec![Reg(0)],
            kinds: vec![
                ValueShape::Bool, // 0: cond
                ValueShape::U64,  // 1: cap
                vec_s.clone(),    // 2: acc0 = VecNew
                vec_s.clone(),    // 3: prev0 = VecNew
                vec_s.clone(),    // 4: prev2 = Phi((B1, prev0), (B2, acc0))
                ValueShape::I64,  // 5: one
                vec_s,            // 6: acc1 = VecPush(acc0, 1)
            ],
            blocks: vec![
                BasicBlock {
                    operations: vec![
                        Op::Const {
                            dest: Reg(1),
                            value: Value::U64(4),
                        },
                        Op::VecNew {
                            dest: Reg(2),
                            capacity: Reg(1),
                        },
                        Op::VecNew {
                            dest: Reg(3),
                            capacity: Reg(1),
                        },
                    ],
                    exit: Some(Exit::Branch {
                        condition: Reg(0),
                        yes: Block(2),
                        no: Block(1),
                    }), fault_target: None,
                },
                BasicBlock {
                    operations: vec![],
                    exit: Some(Exit::Jump(Block(3))), fault_target: None,
                },
                BasicBlock {
                    operations: vec![],
                    exit: Some(Exit::Jump(Block(3))), fault_target: None,
                },
                BasicBlock {
                    operations: vec![
                        Op::Phi {
                            dest: Reg(4),
                            sources: vec![(Block(1), Reg(3)), (Block(2), Reg(2))],
                        },
                        Op::Const {
                            dest: Reg(5),
                            value: Value::I64(1),
                        },
                        Op::VecPush {
                            dest: Reg(6),
                            source: Reg(2),
                            value: Reg(5),
                        },
                    ],
                    exit: Some(Exit::Return(Reg(4))), fault_target: None,
                },
            ],
            captures: vec![],
            recoverable: false,
            file: None,
            locations: vec![],
            const_tables: vec![],
            borrowed_params: vec![false],
        };
        let facts = FunctionAliasFacts::analyze(&func);
        assert!(facts.may_share_handle(Reg(2), Reg(4)));
        let mut live_after = HashSet::new();
        live_after.insert(Reg(4));
        assert!(
            !facts.can_mutate_in_place(Reg(2), &live_after, &HashMap::new()),
            "VecPush on acc0 while Phi snapshot prev2 is live must not mutate in place"
        );
    }

    #[test]
    fn loop_carried_clean_struct_still_preserves_in_place_disjoint_field_updates() {
        // Performance regression guard: normal loop `st = Phi(st0, Record([MapPut(st.0), VecPush(st.1), st.2]))`
        // must preserve `can_mutate_in_place == true` for BOTH `st.0` and `st.1`!
        let player = make_player_shape();
        let map_s =
            ValueShape::Map(Box::new(ValueShape::tuple([ValueShape::HeapText, ValueShape::U64])));
        let vec_s = ValueShape::Vector(Box::new(ValueShape::U64));
        let func = Function {
            name: "player_loop_perf".into(),
            signature: Signature {
                parameters: vec![player.clone(), ValueShape::HeapText, ValueShape::Bool],
                result: Some(player.clone()),
            },
            parameters: vec![Reg(0), Reg(1), Reg(2)],
            kinds: vec![
                player.clone(),   // 0: st0
                ValueShape::HeapText, // 1: key
                ValueShape::Bool, // 2: cond
                player.clone(),   // 3: st = Phi(st0, st_next)
                map_s.clone(),    // 4: f0 = Field(st, 0)
                vec_s.clone(),    // 5: f1 = Field(st, 1)
                ValueShape::U64,  // 6: one
                map_s,            // 7: f0_new = MapPut(f0, key, 1)
                vec_s,            // 8: f1_new = VecPush(f1, 1)
                ValueShape::HeapText, // 9: f2 = Field(st, 2)
                player,           // 10: st_next = Record([f0_new, f1_new, f2])
            ],
            blocks: vec![
                BasicBlock {
                    operations: vec![],
                    exit: Some(Exit::Jump(Block(1))), fault_target: None,
                },
                BasicBlock {
                    operations: vec![Op::Phi {
                        dest: Reg(3),
                        sources: vec![(Block(0), Reg(0)), (Block(2), Reg(10))],
                    }],
                    exit: Some(Exit::Branch {
                        condition: Reg(2),
                        yes: Block(2),
                        no: Block(3),
                    }), fault_target: None,
                },
                BasicBlock {
                    operations: vec![
                        Op::Field {
                            dest: Reg(4),
                            source: Reg(3),
                            index: 0,
                        },
                        Op::Field {
                            dest: Reg(5),
                            source: Reg(3),
                            index: 1,
                        },
                        Op::Const {
                            dest: Reg(6),
                            value: Value::U64(1),
                        },
                        Op::MapPut {
                            dest: Reg(7),
                            source: Reg(4),
                            key: Reg(1),
                            value: Reg(6),
                        },
                        Op::VecPush {
                            dest: Reg(8),
                            source: Reg(5),
                            value: Reg(6),
                        },
                        Op::Field {
                            dest: Reg(9),
                            source: Reg(3),
                            index: 2,
                        },
                        Op::Record {
                            dest: Reg(10),
                            fields: vec![Reg(7), Reg(8), Reg(9)],
                        },
                    ],
                    exit: Some(Exit::Jump(Block(1))), fault_target: None,
                },
                BasicBlock {
                    operations: vec![],
                    exit: Some(Exit::Return(Reg(3))), fault_target: None,
                },
            ],
            captures: vec![],
            recoverable: false,
            file: None,
            locations: vec![],
            const_tables: vec![],
            borrowed_params: vec![false, false, false],
        };
        let facts = FunctionAliasFacts::analyze(&func);
        let mut live_at_map_put = HashSet::new();
        live_at_map_put.insert(Reg(3)); // st still live for Field(st, 2)
        live_at_map_put.insert(Reg(5)); // f1 already extracted and live for VecPush!
        assert!(
            facts.can_mutate_in_place(Reg(4), &live_at_map_put, &HashMap::new()),
            "loop-carried PlayerState must keep moved=1 in-place MapPut on skills while bag and st are live"
        );
        let mut live_at_vec_push = HashSet::new();
        live_at_vec_push.insert(Reg(3));
        live_at_vec_push.insert(Reg(7));
        assert!(
            facts.can_mutate_in_place(Reg(5), &live_at_vec_push, &HashMap::new()),
            "loop-carried PlayerState must keep moved=1 in-place VecPush on bag while skills_new and st are live"
        );
    }

    #[test]
    fn self_aliased_cross_field_with_field_in_loop_blocks_disjoint_field_assumption() {
        // If a loop body creates intra-struct cross-field aliasing (`WithField(st, 0, Field(st, 1))`),
        // `self_aliased` propagates across the loop `Phi` so `Field(st, 0)` and `Field(st, 1)` are
        // no longer treated as disjoint on subsequent iterations.
        let vec_s = ValueShape::Vector(Box::new(ValueShape::U64));
        let pair_s = ValueShape::Struct {
            name: "VecPair".into(),
            fields: vec![("a".into(), vec_s.clone()), ("b".into(), vec_s.clone())],
        };
        let func = Function {
            name: "self_aliased_loop".into(),
            signature: Signature {
                parameters: vec![pair_s.clone(), ValueShape::Bool],
                result: Some(pair_s.clone()),
            },
            parameters: vec![Reg(0), Reg(1)],
            kinds: vec![
                pair_s.clone(),  // 0: st0
                ValueShape::Bool, // 1: cond
                pair_s.clone(),  // 2: st = Phi(st0, st_next)
                vec_s.clone(),   // 3: a = Field(st, 0)
                vec_s.clone(),   // 4: b = Field(st, 1)
                ValueShape::U64, // 5: one
                vec_s,           // 6: a_new = VecPush(a, 1)
                pair_s,          // 7: st_next = WithField(st, 0, b)
            ],
            blocks: vec![
                BasicBlock {
                    operations: vec![],
                    exit: Some(Exit::Jump(Block(1))), fault_target: None,
                },
                BasicBlock {
                    operations: vec![Op::Phi {
                        dest: Reg(2),
                        sources: vec![(Block(0), Reg(0)), (Block(2), Reg(7))],
                    }],
                    exit: Some(Exit::Branch {
                        condition: Reg(1),
                        yes: Block(2),
                        no: Block(3),
                    }), fault_target: None,
                },
                BasicBlock {
                    operations: vec![
                        Op::Field {
                            dest: Reg(3),
                            source: Reg(2),
                            index: 0,
                        },
                        Op::Field {
                            dest: Reg(4),
                            source: Reg(2),
                            index: 1,
                        },
                        Op::Const {
                            dest: Reg(5),
                            value: Value::U64(1),
                        },
                        Op::VecPush {
                            dest: Reg(6),
                            source: Reg(3),
                            value: Reg(5),
                        },
                        Op::WithField {
                            dest: Reg(7),
                            source: Reg(2),
                            index: 0,
                            value: Reg(4),
                        },
                    ],
                    exit: Some(Exit::Jump(Block(1))), fault_target: None,
                },
                BasicBlock {
                    operations: vec![],
                    exit: Some(Exit::Return(Reg(2))), fault_target: None,
                },
            ],
            captures: vec![],
            recoverable: false,
            file: None,
            locations: vec![],
            const_tables: vec![],
            borrowed_params: vec![false, false],
        };
        let facts = FunctionAliasFacts::analyze(&func);
        assert!(
            facts.may_share_handle(Reg(3), Reg(4)),
            "cross-field WithField(st, 0, st.1) must disable disjointness between st.0 and st.1"
        );
    }
}
