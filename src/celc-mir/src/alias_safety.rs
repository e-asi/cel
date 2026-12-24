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
    /// Direct `Op::Index` / `Op::Clone` container source (accounts for JIT `find_elided_clones` at call sites).
    pub elidable_read_source: Vec<Option<Reg>>,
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
            };
        }
        let mut param_aliased = vec![false; n];
        let mut alias_roots: Vec<Vec<Reg>> = vec![Vec::new(); n];
        let mut field_origin = vec![None; n];
        let mut elidable_read_source = vec![None; n];

        for (idx, &param_reg) in function.parameters.iter().enumerate() {
            if param_reg.0 < n && is_non_copy[param_reg.0] && function.is_param_borrowed(idx) {
                param_aliased[param_reg.0] = true;
            }
        }

        for block in &function.blocks {
            for op in &block.operations {
                match op {
                    Op::Field {
                        dest,
                        source,
                        index,
                    } if dest.0 < n => {
                        field_origin[dest.0] = Some((*source, *index));
                    }
                    Op::Index { dest, source, .. } | Op::Clone { dest, source }
                        if dest.0 < n && is_non_copy[dest.0] =>
                    {
                        elidable_read_source[dest.0] = Some(*source);
                    }
                    _ => {}
                }
            }
        }

        // Fixed-point propagation across all 44 `celc_mir::nested::Op` variants.
        // Intentionally written WITHOUT a wildcard `_ =>` arm so `rustc` forces explicit
        // classification whenever a new `Op` variant is added to Typed MIR.
        loop {
            let mut changed = false;
            for block in &function.blocks {
                for op in &block.operations {
                    match op {
                        // 1. Operations with no register destination.
                        Op::CallUnit { .. } => {}

                        // 2. Pure scalar/Copy-producing or freshly allocated independent container ops.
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
                        | Op::TextClone { .. }
                        | Op::VecClone { .. }
                        | Op::Clone { .. }
                        | Op::Index { .. }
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
                        | Op::MapGet { .. }
                        | Op::Call { .. } => {}

                        // 3. Control-flow SSA join: inherit `param_aliased` and `alias_roots` from
                        //    incoming registers without adding the incoming SSA register itself as an
                        //    aggregate parent root (preserving O(1) in-place loop accumulators).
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
                                    let inherited = alias_roots[src.0].clone();
                                    for r in inherited {
                                        if r != *dest && push_unique(&mut alias_roots[dest.0], r) {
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
                            }
                        }
                        Op::WithField {
                            dest,
                            source,
                            value,
                            ..
                        } => {
                            if dest.0 < n && is_non_copy[dest.0] {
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

        Self {
            param_aliased,
            alias_roots,
            field_origin,
            elidable_read_source,
        }
    }

    /// Direct top-down field index path `[outer_idx, ..., inner_idx]` from `ancestor` to `reg`
    /// if `reg` is derived from `ancestor` purely by a chain of `Op::Field` projections.
    fn field_path_from(&self, mut reg: Reg, ancestor: Reg) -> Option<Vec<usize>> {
        let mut rev_path = Vec::new();
        for _ in 0..32 {
            if reg == ancestor {
                rev_path.reverse();
                return Some(rev_path);
            }
            let (parent, idx) = self.field_origin.get(reg.0).copied().flatten()?;
            rev_path.push(idx);
            reg = parent;
        }
        None
    }

    /// True iff non-Copy registers `a` and `b` may share an underlying `u64` Arena handle.
    ///
    /// Catches ancestor-descendant pairs (`x` vs `x.s`, `b` vs `BoxBin { b }`) as well as
    /// duplicate projections of the same field (`t1 = x.s` vs `t2 = x.s` after `x` dies),
    /// while proving disjointness for distinct fields of an unaliased struct (`a = p.0` vs `b = p.1`).
    pub fn may_share_handle(&self, a: Reg, b: Reg) -> bool {
        if a == b {
            return true;
        }
        if a.0 >= self.alias_roots.len() || b.0 >= self.alias_roots.len() {
            return false;
        }
        if self.alias_roots[a.0].contains(&b) || self.alias_roots[b.0].contains(&a) {
            return true;
        }
        for &r in &self.alias_roots[a.0] {
            if self.alias_roots[b.0].contains(&r) {
                if let (Some(pa), Some(pb)) = (self.field_path_from(a, r), self.field_path_from(b, r))
                {
                    if pa.iter().zip(&pb).any(|(ia, ib)| ia != ib) {
                        continue;
                    }
                }
                return true;
            }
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
        !live_after
            .iter()
            .any(|&other| other != source && self.may_share_handle(source, other))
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
            if other == source || overwrite_chain.contains(&other) {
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
    let count = function.blocks.len();
    if count == 0 {
        return Some(Vec::new());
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
    Some(live_out)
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

    // Every lowered MIR compilation unit is a closed whole-program call graph whose external
    // entry points receive freshly marshaled owned values from the Rust host. Start at the
    // lattice bottom (`false`) and monotonically flip `false -> true` whenever any internal
    // call site retains or shares a passed handle.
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
                                let shares_with_live = live
                                    .iter()
                                    .any(|&other| other != arg && facts.may_share_handle(arg, other));
                                let shares_with_other_arg =
                                    args.iter().enumerate().any(|(j, &oa)| {
                                        j != k && facts.may_share_handle(arg, oa)
                                    });
                                let elided_container_shared = arg.0
                                    < facts.elidable_read_source.len()
                                    && facts.elidable_read_source[arg.0].is_some_and(|src| {
                                        live.contains(&src)
                                            || (src.0 < facts.param_aliased.len()
                                                && facts.param_aliased[src.0])
                                            || live
                                                .iter()
                                                .any(|&other| facts.may_share_handle(src, other))
                                            || args
                                                .iter()
                                                .any(|&oa| facts.may_share_handle(src, oa))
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
