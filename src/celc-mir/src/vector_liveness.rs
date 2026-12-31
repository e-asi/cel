//! Last-use information for the verified Typed MIR backends.
//! Native code tracks reusable heap buffers; the interpreter tracks every
//! owned (non-copy) register. A Phi uses its incoming register on the
//! corresponding predecessor edge, before replacing any destination.
use crate::nested::{self, operand_iter, Exit, Function, Op, Reg};
use crate::sum_layout::ValueShape;
use std::collections::{HashMap, HashSet};

mod private_vec;
pub use private_vec::private_vec_resets;

/// Index reads dominated by the true edge of i < len(v). Only follow
/// single-predecessor regions: joins and loop headers start a new region,
/// so a proof cannot survive a bypass or a new iteration of an SSA value.
/// Exact register identity is required for both the collection and index.
/// The forest walk is linear in CFG size and uses an undoable proof map.
pub fn guarded_indices(f: &Function) -> HashMap<Reg, Reg> {
    let mut definitions = vec![None; f.kinds.len()];
    let mut def_block: Vec<Option<usize>> = vec![None; f.kinds.len()];
    let mut predecessors = vec![0usize; f.blocks.len()];
    let mut all_preds: Vec<Vec<usize>> = vec![Vec::new(); f.blocks.len()];
    let mut parent=vec![0usize;f.blocks.len()];
    let mut alias: Vec<Reg> = (0..f.kinds.len()).map(Reg).collect();
    for (from,block) in f.blocks.iter().enumerate() {
        for op in &block.operations {
            for r in nested::defined_register_iter(op) {
                definitions[r.0] = Some(op);
                def_block[r.0] = Some(from);
            }
            if let Op::WithIndex { dest, source, .. } = op {
                // In-place/copy element update preserves vector length.
                alias[dest.0] = *source;
            }
            if let Op::Phi { dest, sources } = op {
                let mut other = sources.iter().map(|(_, r)| *r).filter(|r| r != dest);
                if let Some(first) = other.next() {
                    if other.all(|r| r == first) {
                        alias[dest.0] = first;
                    }
                }
            }
        }
        let mut edge=|to:nested::Block|{predecessors[to.0]+=1;all_preds[to.0].push(from);parent[to.0]=from;};
        match block.exit {
            Some(Exit::Jump(to))=>edge(to),
            Some(Exit::Branch{yes,no,..})=>{edge(yes);edge(no);}
            _=>{}
        }
        if let Some(ft) = block.fault_target {
            edge(ft);
        }
    }
    // Fixed-point propagation for length-preserving Phi loops:
    // e.g. `v_phi = Phi(v_init, WithIndex(v_phi, ...))` => `alias[v_phi] = v_init`.
    let resolve_root = |alias: &[Reg], mut r: Reg| -> Reg {
        for _ in 0..16 {
            if alias[r.0] == r {
                break;
            }
            r = alias[r.0];
        }
        r
    };
    let mut changed = true;
    while changed {
        changed = false;
        for block in &f.blocks {
            for op in &block.operations {
                if let Op::Phi { dest, sources } = op {
                    if alias[dest.0] != *dest {
                        continue;
                    }
                    let mut init_root: Option<Reg> = None;
                    let mut ok = true;
                    for &(_, src) in sources {
                        let root = resolve_root(&alias, src);
                        if root == *dest {
                            continue;
                        }
                        if let Some(prev) = init_root {
                            if prev != root {
                                ok = false;
                                break;
                            }
                        } else {
                            init_root = Some(root);
                        }
                    }
                    if ok {
                        if let Some(root) = init_root {
                            alias[dest.0] = root;
                            changed = true;
                        }
                    }
                }
            }
        }
    }
    let mut const_u64: Vec<Option<u64>> = vec![None; f.kinds.len()];
    for (r, def) in definitions.iter().enumerate() {
        match def {
            Some(Op::Const { value: crate::sum_layout::Value::U64(v), .. }) => const_u64[r] = Some(*v),
            Some(Op::Const { value: crate::sum_layout::Value::I64(v), .. }) if *v >= 0 => const_u64[r] = Some(*v as u64),
            _ => {}
        }
    }
    for (r, def) in definitions.iter().enumerate() {
        if const_u64[r].is_none() {
            if let Some(Op::Binary { op: nested::Binary::Add, left, right, .. }) = def {
                if let (Some(a), Some(b)) = (const_u64[left.0], const_u64[right.0]) {
                    const_u64[r] = a.checked_add(b);
                }
            }
        }
    }
    type Fact=((Reg,Reg),Reg);
    let mut facts:Vec<Option<Fact>>=vec![None;f.blocks.len()];
    let mut extra_facts: Vec<Vec<Fact>> = vec![Vec::new(); f.blocks.len()];
    let mut add_const_defs: HashMap<(Reg, u64), Vec<Reg>> = HashMap::new();
    let mut reg_add_const: Vec<Option<(Reg, u64)>> = vec![None; f.kinds.len()];
    for (r, def) in definitions.iter().enumerate() {
        if let Some(Op::Binary { op: nested::Binary::Add, left, right, .. }) = def {
            if f.kinds[r] == ValueShape::U64 && f.kinds[left.0] == ValueShape::U64 && f.kinds[right.0] == ValueShape::U64 {
                if let Some(k) = const_u64[right.0].filter(|&k| k <= 16) {
                    reg_add_const[r] = Some((*left, k));
                    add_const_defs.entry((*left, k)).or_default().push(Reg(r));
                } else if let Some(k) = const_u64[left.0].filter(|&k| k <= 16) {
                    reg_add_const[r] = Some((*right, k));
                    add_const_defs.entry((*right, k)).or_default().push(Reg(r));
                }
            }
        }
    }
    // Canonicalize pure scalar SSA registers (Clone and identical bitwise-with-constant ops)
    // so guard equalities like `(b0 band 15) == 3` apply when the arm body recomputes `b0 band 15`.
    let mut scalar_canon: Vec<Reg> = (0..f.kinds.len()).map(Reg).collect();
    let mut pure_bits_canon: HashMap<(u8, Reg, u64), Reg> = HashMap::new();
    for (r, def) in definitions.iter().enumerate() {
        match def {
            Some(Op::Clone { source, .. })
                if matches!(f.kinds[r], ValueShape::U64 | ValueShape::I64) =>
            {
                scalar_canon[r] = scalar_canon[source.0];
            }
            Some(Op::Binary {
                op: nested::Binary::Bits(bop),
                left,
                right,
                ..
            }) if matches!(f.kinds[r], ValueShape::U64 | ValueShape::I64) => {
                if let Some(k) = const_u64[right.0] {
                    let (tag, shift_ok) = match bop {
                        celc_parser::bitwise::Bitwise::And => (0u8, true),
                        celc_parser::bitwise::Bitwise::Or => (1u8, true),
                        celc_parser::bitwise::Bitwise::Xor => (2u8, true),
                        celc_parser::bitwise::Bitwise::Left => (3u8, k < 64),
                        celc_parser::bitwise::Bitwise::Right => (4u8, k < 64),
                    };
                    if shift_ok {
                        let key = (tag, scalar_canon[left.0], k);
                        let canon = *pure_bits_canon.entry(key).or_insert(Reg(r));
                        scalar_canon[r] = canon;
                    }
                }
            }
            _ => {}
        }
    }
    // Minimum proven sequence length on a single-predecessor branch edge: (vroot, min_len, len_reg)
    let mut min_len_facts: Vec<Option<(Reg, u64, Reg)>> = vec![None; f.blocks.len()];
    // Proven register equality to a constant u64 on a single-predecessor branch edge: (reg, k)
    let mut eq_const_facts: Vec<Option<(Reg, u64)>> = vec![None; f.blocks.len()];
    let mut children=vec![Vec::new();f.blocks.len()];
    let mut roots=Vec::new();
    let len_source = |r: Reg| -> Option<(Reg, Reg)> {
        let root = resolve_root(&alias, r);
        if let Some(Op::Len { dest, source }) = definitions[root.0] {
            if matches!(f.kinds[source.0], ValueShape::Vector(_) | ValueShape::Binary) {
                return Some((resolve_root(&alias, *source), *dest));
            }
        }
        None
    };
    for block in 0..f.blocks.len(){
        if block==0||predecessors[block]!=1{roots.push(block);continue;}
        let from=parent[block];
        children[from].push(block);
        let Some(Exit::Branch{condition,yes,no})=f.blocks[from].exit else{continue;};
        let is_yes = yes.0 == block;
        let is_no = no.0 == block;
        if !is_yes && !is_no { continue; }
        // Record constant-length bounds and constant-register equalities on both yes and no edges.
        match definitions[condition.0] {
            Some(Op::Equal { left, right, .. }) if is_yes => {
                if let (Some((vr, lr)), Some(k)) = (len_source(*left), const_u64[right.0]) {
                    min_len_facts[block] = Some((vr, k, lr));
                } else if let (Some(k), Some((vr, lr))) = (const_u64[left.0], len_source(*right)) {
                    min_len_facts[block] = Some((vr, k, lr));
                } else if let Some(k) = const_u64[right.0] {
                    eq_const_facts[block] = Some((scalar_canon[left.0], k));
                } else if let Some(k) = const_u64[left.0] {
                    eq_const_facts[block] = Some((scalar_canon[right.0], k));
                }
            }
            Some(Op::Binary { op: nested::Binary::GreaterEqual, left, right, .. }) if is_yes => {
                if let (Some((vr, lr)), Some(k)) = (len_source(*left), const_u64[right.0]) {
                    min_len_facts[block] = Some((vr, k, lr));
                }
            }
            Some(Op::Binary { op: nested::Binary::Greater, left, right, .. }) if is_yes => {
                if let (Some((vr, lr)), Some(k)) = (len_source(*left), const_u64[right.0]) {
                    min_len_facts[block] = Some((vr, k.saturating_add(1), lr));
                }
            }
            Some(Op::Binary { op: nested::Binary::LessEqual, left, right, .. }) if is_yes => {
                if let (Some(k), Some((vr, lr))) = (const_u64[left.0], len_source(*right)) {
                    min_len_facts[block] = Some((vr, k, lr));
                }
            }
            Some(Op::Binary { op: nested::Binary::Less, left, right, .. }) if is_yes => {
                if let (Some(k), Some((vr, lr))) = (const_u64[left.0], len_source(*right)) {
                    min_len_facts[block] = Some((vr, k.saturating_add(1), lr));
                }
            }
            Some(Op::Binary { op: nested::Binary::Less, left, right, .. }) if is_no => {
                if let (Some((vr, lr)), Some(k)) = (len_source(*left), const_u64[right.0]) {
                    min_len_facts[block] = Some((vr, k, lr));
                }
            }
            Some(Op::Binary { op: nested::Binary::LessEqual, left, right, .. }) if is_no => {
                if let (Some((vr, lr)), Some(k)) = (len_source(*left), const_u64[right.0]) {
                    min_len_facts[block] = Some((vr, k.saturating_add(1), lr));
                }
            }
            _ => {}
        }
        if !is_yes { continue; }
        match definitions[condition.0] {
            Some(Op::Binary{op:nested::Binary::Less,left,right,..}) => {
                if let Some((vroot, len_reg)) = len_source(*right) {
                    if f.kinds[left.0]==ValueShape::U64 {
                        facts[block]=Some(((vroot,*left),len_reg));
                        if let Some((base_r, k)) = reg_add_const[left.0] {
                            extra_facts[block].push(((vroot, base_r), len_reg));
                            for j in 1..=k {
                                if let Some(r_list) = add_const_defs.get(&(base_r, j)) {
                                    for &rj in r_list {
                                        extra_facts[block].push(((vroot, rj), len_reg));
                                    }
                                }
                            }
                        }
                    }
                }
            }
            Some(Op::Binary{op:nested::Binary::LessEqual,left,right,..}) => {
                if let Some((vroot, len_reg)) = len_source(*right) {
                    if f.kinds[left.0]==ValueShape::U64 {
                        if let Some((base_r, k)) = reg_add_const[left.0].filter(|&(_, k)| k >= 1) {
                            extra_facts[block].push(((vroot, base_r), len_reg));
                            for j in 1..k {
                                if let Some(r_list) = add_const_defs.get(&(base_r, j)) {
                                    for &rj in r_list {
                                        extra_facts[block].push(((vroot, rj), len_reg));
                                    }
                                }
                            }
                        }
                    }
                }
            }
            Some(Op::Binary{op:nested::Binary::Greater,left,right,..})
                if len_source(*left).is_some() =>
            {
                if let Some((vroot, len_reg)) = len_source(*left) {
                    if f.kinds[right.0]==ValueShape::U64 {
                        facts[block]=Some(((vroot,*right),len_reg));
                    }
                }
            }
            Some(Op::Binary{op:nested::Binary::Greater,left:idx_reg,right:zero_reg,..})
                if f.kinds[idx_reg.0]==ValueShape::U64
                    && matches!(definitions[zero_reg.0], Some(Op::Const{value:crate::sum_layout::Value::U64(0),..})) =>
            {
                // Find `sub_dest = idx_reg - 1` inside `block`.
                let sub_dest = f.blocks[block].operations.iter().find_map(|op| match op {
                    Op::Binary{dest,op:nested::Binary::Subtract,left,right}
                        if left == idx_reg && matches!(definitions[right.0], Some(Op::Const{value:crate::sum_layout::Value::U64(1),..})) => Some(*dest),
                    _ => None,
                });
                if let Some(sub_dest) = sub_dest {
                    // Case A: `no = len(v); if no > 0 { v[no - 1] }`
                    if let Some(Op::Len{dest:len_reg,source:vector}) = definitions[idx_reg.0] {
                        if matches!(f.kinds[vector.0],ValueShape::Vector(_)|ValueShape::Binary) {
                            facts[block]=Some(((*vector,sub_dest),*len_reg));
                        }
                    } else if let Some(Op::Phi{sources,..}) = definitions[idx_reg.0] {
                        // Case B: `i = len(v); while i > 0 { i -= 1; v[i] }`
                        // Also handles short-circuit `while pos > 0 andalso v[pos - 1] > x { pos -= 1; }`
                        // where the back-edge `pos - 1` is a separate register from `sub_dest`.
                        if sources.len() == 2 {
                            let (mut init_len, mut back_pred) = (None, None);
                            for &(pred_blk, src) in sources {
                                let is_dec = src == sub_dest || matches!(
                                    definitions[src.0],
                                    Some(Op::Binary { op: nested::Binary::Subtract, left, right, .. })
                                        if left == idx_reg && const_u64[right.0] == Some(1)
                                );
                                if is_dec {
                                    back_pred = Some(pred_blk.0);
                                } else if let Some(Op::Len{dest:len_reg,source:vector}) = definitions[src.0] {
                                    if matches!(f.kinds[vector.0],ValueShape::Vector(_)|ValueShape::Binary) {
                                        init_len = Some((*vector, *len_reg));
                                    }
                                }
                            }
                            if let (Some(bp), Some((vector, len_reg))) = (back_pred, init_len) {
                                // Collect all blocks in the natural loop of `idx_reg`'s Phi header
                                // (plus `block`) and verify `vector` has no length-changing mutation.
                                let vroot = resolve_root(&alias, vector);
                                let mut loop_blks = HashSet::new();
                                loop_blks.insert(block);
                                if let Some(phi_blk) = def_block[idx_reg.0] {
                                    loop_blks.insert(phi_blk);
                                    let mut stack = vec![bp];
                                    while let Some(b) = stack.pop() {
                                        if loop_blks.insert(b) && b != phi_blk {
                                            for &p in &all_preds[b] {
                                                if !loop_blks.contains(&p) {
                                                    stack.push(p);
                                                }
                                            }
                                        }
                                    }
                                }
                                let mutated = loop_blks.iter().any(|&b| {
                                    f.blocks[b].operations.iter().any(|op| {
                                        !matches!(op, Op::Clone { .. } | Op::VecClone { .. } | Op::WithIndex { .. })
                                            && updated_source(op).is_some_and(|s| s == vector || resolve_root(&alias, s) == vroot)
                                    })
                                });
                                if !mutated {
                                    facts[block] = Some(((vroot, sub_dest), len_reg));
                                }
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }
    let has_rem_len = f.blocks.iter().flat_map(|b| &b.operations).any(|op| {
        matches!(op, Op::Binary { op: nested::Binary::Remainder, right, .. }
            if matches!(definitions[right.0], Some(Op::Len { .. })))
    });
    // Avoid a second graph walk for the common case with no eligible guards.
    if !has_rem_len
        && facts.iter().all(Option::is_none)
        && extra_facts.iter().all(Vec::is_empty)
        && min_len_facts.iter().all(Option::is_none)
        && eq_const_facts.iter().all(Option::is_none)
    {
        return HashMap::new();
    }
    enum Visit {
        Enter(usize),
        Leave(
            Vec<((Reg, Reg), Option<Reg>)>,
            Vec<(Reg, Option<(u64, Reg)>)>,
            Vec<(Reg, Option<u64>)>,
        ),
    }
    let mut work: Vec<_> = roots.into_iter().rev().map(Visit::Enter).collect();
    let mut active = HashMap::new();
    let mut active_min_len: HashMap<Reg, (u64, Reg)> = HashMap::new();
    let mut active_eq_const: HashMap<Reg, u64> = HashMap::new();
    let mut slice_len_reg: HashMap<Reg, Reg> = HashMap::new();
    for block in &f.blocks {
        for op in &block.operations {
            if let Op::Slice { dest, start, end, .. } = op {
                if let Some(Op::Binary { op: nested::Binary::Add, left, right, .. }) = definitions[end.0] {
                    let same = |a: Reg, b: Reg| a == b || (const_u64[a.0].is_some() && const_u64[a.0] == const_u64[b.0]);
                    if same(*left, *start) {
                        slice_len_reg.insert(*dest, scalar_canon[right.0]);
                    } else if same(*right, *start) {
                        slice_len_reg.insert(*dest, scalar_canon[left.0]);
                    }
                }
            }
        }
    }
    let mut guards = HashMap::new();
    while let Some(visit) = work.pop() {
        match visit {
            Visit::Enter(block) => {
                let mut undos = Vec::new();
                let mut min_undos = Vec::new();
                let mut eq_undos = Vec::new();
                if let Some((key, length)) = facts[block] {
                    undos.push((key, active.insert(key, length)));
                }
                for &(key, length) in &extra_facts[block] {
                    undos.push((key, active.insert(key, length)));
                }
                if let Some((vr, k, lr)) = min_len_facts[block] {
                    let prev = active_min_len.get(&vr).copied();
                    if prev.is_none_or(|(pk, _)| k > pk) {
                        min_undos.push((vr, active_min_len.insert(vr, (k, lr))));
                    }
                }
                if let Some((r, k)) = eq_const_facts[block] {
                    eq_undos.push((r, active_eq_const.insert(r, k)));
                }
                for op in &f.blocks[block].operations {
                    if let Op::Binary { dest, op: nested::Binary::Remainder, right, .. } = op {
                        if f.kinds[dest.0] == ValueShape::U64 {
                            if let Some((vroot, len_reg)) = len_source(*right) {
                                let key = (vroot, *dest);
                                undos.push((key, active.insert(key, len_reg)));
                            }
                        }
                    }
                    let idx_access = match op {
                        Op::Index { dest, source, index } => Some((*dest, *source, *index)),
                        Op::WithIndex { dest, source, index, .. } => Some((*dest, *source, *index)),
                        _ => None,
                    };
                    if let Some((dest, source, index)) = idx_access {
                        let root = resolve_root(&alias, source);
                        if let Some(length) = active.get(&(source, index)).or_else(|| active.get(&(root, index))) {
                            guards.insert(dest, *length);
                        } else if let Some(k) = const_u64[index.0] {
                            if let Some(&(min_k, len_reg)) = active_min_len.get(&source).or_else(|| active_min_len.get(&root)) {
                                if k < min_k {
                                    guards.insert(dest, len_reg);
                                }
                            } else if let Some(&len_var) = slice_len_reg.get(&source) {
                                if let Some(&eq_k) = active_eq_const.get(&len_var) {
                                    if k < eq_k {
                                        guards.insert(dest, len_var);
                                    }
                                }
                            }
                        }
                    }
                    // Invalidate min_len if a shrinking mutation happens on a vector.
                    if !matches!(op, Op::VecPush { .. } | Op::WithIndex { .. }) {
                        if let Some(mutated) = updated_source(op) {
                            let mroot = resolve_root(&alias, mutated);
                            if let Some(prev) = active_min_len.remove(&mroot) {
                                min_undos.push((mroot, Some(prev)));
                            }
                        }
                    }
                }
                work.push(Visit::Leave(undos, min_undos, eq_undos));
                work.extend(children[block].iter().rev().copied().map(Visit::Enter));
            }
            Visit::Leave(undos, min_undos, eq_undos) => {
                for (key, previous) in undos.into_iter().rev() {
                    if let Some(length) = previous { active.insert(key, length); } else { active.remove(&key); }
                }
                for (key, previous) in min_undos.into_iter().rev() {
                    if let Some(prev) = previous { active_min_len.insert(key, prev); } else { active_min_len.remove(&key); }
                }
                for (key, previous) in eq_undos.into_iter().rev() {
                    if let Some(prev) = previous { active_eq_const.insert(key, prev); } else { active_eq_const.remove(&key); }
                }
            }
        }
    }
    guards
}

/// True for values that own a dynamic heap container (Vec, Map, Binary, String,
/// Heap, or an aggregate containing one). Flat scalar structs are excluded so
/// the resumable scalar JIT can keep reusing their pre-allocated Record slots.
fn owns_heap_container(shape: &ValueShape) -> bool {
    match shape {
        ValueShape::Vector(_)
        | ValueShape::Map(_)
        | ValueShape::Binary
        | ValueShape::Text
        | ValueShape::HeapText
        | ValueShape::Array(_, _)
        | ValueShape::Slice(_) => true,
        ValueShape::Struct { fields, .. } => fields.iter().any(|(_, s)| owns_heap_container(s)),
        ValueShape::Option(inner) => owns_heap_container(inner),
        ValueShape::Result(ok, err) => owns_heap_container(ok) || owns_heap_container(err),
        ValueShape::Enum { variants, .. } => variants
            .iter()
            .any(|(_, payload)| payload.as_ref().is_some_and(owns_heap_container)),
        _ => false,
    }
}

/// The owned operand an update or copy consumes to build its result.
pub fn updated_source(op: &Op) -> Option<Reg> {
    match op {
        Op::WithIndex { source, .. }
        | Op::WithField { source, .. }
        | Op::MapPut { source, .. }
        | Op::MapRemove { source, .. }
        | Op::BinaryPush { source, .. }
        | Op::VecFrom { source, .. }
        | Op::VecPush { source, .. }
        | Op::VecInsert { source, .. }
        | Op::VecReserve { source, .. }
        | Op::VecClear { source, .. }
        | Op::VecExtend { source, .. }
        | Op::VecTruncate { source, .. }
        | Op::VecReverse { source, .. }
        | Op::VecSwap { source, .. }
        | Op::VecPop { source, .. }
        | Op::VecRemove { source, .. }
        | Op::Clone { source, .. }
        | Op::VecClone { source, .. }
        | Op::TextClone { source, .. } => Some(*source),
        Op::TextConcat { left, .. } | Op::BinaryConcat { left, .. } => Some(*left),
        _ => None,
    }
}

#[derive(Clone, Copy)]
pub enum Transfer {
    Copy,
    Move,
}
#[derive(Clone, Copy)]
pub struct Phi {
    pub dest: Reg,
    pub source: Reg,
    pub transfer: Transfer,
}

pub struct PhiEdge {
    pub assignments: Vec<Phi>,
    pub requires_staging: bool,
}

#[derive(Default)]
pub struct VectorPlan {
    phis: HashMap<(usize, usize), PhiEdge>,
    pushes: HashSet<(usize, usize)>,
    updates: HashSet<(usize, usize)>,
    call_moves: HashMap<(usize, usize), u64>,
    field_steals: HashSet<(usize, usize)>,
}

impl VectorPlan {
    pub fn phi_edge(&self, block: usize, predecessor: usize) -> Option<&PhiEdge> {
        self.phis.get(&(block, predecessor))
    }

    pub fn moves_push_source(&self, block: usize, operation: usize) -> bool {
        self.pushes.contains(&(block, operation))
    }

    /// The operation's `updated_source` is dead afterwards and is not
    /// another operand of the same operation, so it may be taken instead of copied.
    pub fn moves_update_source(&self, block: usize, operation: usize) -> bool {
        self.updates.contains(&(block, operation))
    }

    /// Bitmask of dead non-duplicated operands for `Call`/`CallUnit`/`Record`/`WithField`/`Make`.
    pub fn call_move_mask(&self, block: usize, operation: usize) -> u64 {
        self.call_moves.get(&(block, operation)).copied().unwrap_or(0)
    }

    /// The `Field` operation may steal its field in-place because a subsequent
    /// `WithField` in the same block overwrites that field with no intervening reads.
    pub fn steals_field(&self, block: usize, operation: usize) -> bool {
        self.field_steals.contains(&(block, operation))
    }

    pub fn build(function: &Function, retained: Option<&HashMap<usize, Vec<Reg>>>) -> Option<Self> {
        Self::analyze(function, retained)
    }

    fn analyze(
        function: &Function,
        retained: Option<&HashMap<usize, Vec<Reg>>>,
    ) -> Option<Self> {
        let tracked = function
            .kinds
            .iter()
            .map(|kind| !kind.is_copy_value())
            .collect::<Vec<_>>();
        if !tracked.iter().any(|tracked| *tracked) {
            return None;
        }
        let alias_facts = crate::alias_safety::FunctionAliasFacts::analyze(function);
        let is_tracked = |reg: Reg| tracked[reg.0];
        let count = function.blocks.len();
        let mut blocks = (0..count).map(|_| BlockUses::default()).collect::<Vec<_>>();
        let mut incoming = vec![Vec::new(); count];
        for (index, block) in function.blocks.iter().enumerate() {
            let BlockUses {
                defs,
                uses,
                successors,
                exit,
                ..
            } = &mut blocks[index];
            for op in &block.operations {
                if let Op::Phi { dest, sources } = op {
                    for (predecessor, source) in sources {
                        incoming[index].push((predecessor.0, *dest, *source));
                    }
                } else {
                    uses.extend(
                        operand_iter(op).filter(|reg| is_tracked(*reg) && !defs.contains(reg)),
                    );
                }
                defs.extend(nested::defined_register_iter(op).filter(|reg| is_tracked(*reg)));
            }
            match block.exit.as_ref().expect("verified terminator") {
                Exit::Jump(target) => successors.push(target.0),
                Exit::Branch { yes, no, .. } => successors.extend([yes.0, no.0]),
                Exit::Return(reg) if is_tracked(*reg) => {
                    exit.insert(*reg);
                }
                Exit::ReturnCaptured { reply, values } => exit.extend(
                    reply
                        .iter()
                        .chain(values)
                        .copied()
                        .filter(|reg| is_tracked(*reg)),
                ),
                _ => {}
            }
            if let Some(ft) = block.fault_target {
                if !successors.contains(&ft.0) {
                    successors.push(ft.0);
                }
            }
            if let Some(returned) = retained.and_then(|sites| sites.get(&index)) {
                exit.extend(returned.iter().copied().filter(|reg| is_tracked(*reg)));
            }
            uses.extend(exit.iter().copied().filter(|reg| !defs.contains(reg)));
        }
        let mut plan = Self::default();
        for (block, entries) in incoming.into_iter().enumerate() {
            for (from, dest, source) in entries {
                plan.phis
                    .entry((block, from))
                    .or_insert_with(|| PhiEdge {
                        assignments: Vec::new(),
                        requires_staging: true,
                    })
                    .assignments
                    .push(Phi {
                        dest,
                        source,
                        transfer: Transfer::Copy,
                    });
            }
        }
        // Solve live-in/live-out using the actual Phi operands on each edge.
        // Very large graphs can use the conservative copy path.
        let mut live_in = vec![HashSet::new(); count];
        let mut live_out = live_in.clone();
        let mut work = 0usize;
        loop {
            let mut changed = false;
            for (index, block) in blocks.iter().enumerate().rev() {
                let mut out = HashSet::new();
                for &successor in &block.successors {
                    out.extend(live_in[successor].iter().copied());
                    out.extend(
                        plan.phi_edge(successor, index)
                            .into_iter()
                            .flat_map(|edge| &edge.assignments)
                            .map(|phi| phi.source)
                            .filter(|reg| is_tracked(*reg)),
                    );
                }
                let mut entry = block.uses.clone();
                entry.extend(out.iter().copied().filter(|reg| !block.defs.contains(reg)));
                work = work.saturating_add(1 + entry.len() + out.len());
                if work > 4_194_304 {
                    return Some(plan);
                }
                changed |= entry != live_in[index];
                live_in[index] = entry;
                live_out[index] = out;
            }
            if !changed {
                break;
            }
        }
        for (index, block) in function.blocks.iter().enumerate() {
            let live = &mut live_out[index];
            live.extend(&blocks[index].exit);
            let mut pending_with_field: HashMap<Reg, usize> = HashMap::new();
            for (operation, op) in block.operations.iter().enumerate().rev() {
                if matches!(op, Op::Phi { .. }) {
                    break;
                }
                for reg in nested::defined_register_iter(op) {
                    live.remove(&reg);
                    pending_with_field.remove(&reg);
                }
                {
                    if let Op::VecPush { source, value, .. } = op {
                        if source != value
                            && alias_facts.can_mutate_in_place(*source, live, &pending_with_field)
                        {
                            plan.pushes.insert((index, operation));
                        }
                    }
                    if let Some(source) = updated_source(op) {
                        if is_tracked(source)
                            && alias_facts.can_mutate_in_place(source, live, &pending_with_field)
                            && operand_iter(op).filter(|reg| *reg == source).count() == 1
                        {
                            plan.updates.insert((index, operation));
                        }
                    }
                    match op {
                        Op::Call { args, .. } | Op::CallUnit { args, .. } | Op::Record { fields: args, .. } | Op::Array { elements: args, .. } => {
                            let mut mask = 0u64;
                            for (arg_idx, &arg) in args.iter().enumerate() {
                                if arg_idx < 64
                                    && is_tracked(arg)
                                    && owns_heap_container(&function.kinds[arg.0])
                                    && alias_facts.can_elide_clone(arg, live)
                                    && !args.iter().enumerate().any(|(j, &other)| {
                                        j != arg_idx && (other == arg || alias_facts.may_share_handle(arg, other))
                                    })
                                {
                                    mask |= 1u64 << arg_idx;
                                }
                            }
                            if mask != 0 {
                                plan.call_moves.insert((index, operation), mask);
                            }
                        }
                        Op::WithField { source, value, .. } => {
                            if is_tracked(*value)
                                && owns_heap_container(&function.kinds[value.0])
                                && alias_facts.can_elide_clone(*value, live)
                                && value != source
                                && !alias_facts.may_share_handle(*value, *source)
                            {
                                plan.call_moves.insert((index, operation), 1);
                            }
                        }
                        Op::Make { payload: Some(r), .. } => {
                            if is_tracked(*r)
                                && owns_heap_container(&function.kinds[r.0])
                                && alias_facts.can_elide_clone(*r, live)
                            {
                                plan.call_moves.insert((index, operation), 1);
                            }
                        }
                        Op::Field { source, index: field_idx, .. } => {
                            if is_tracked(*source) && owns_heap_container(&function.kinds[source.0]) {
                                if alias_facts.can_elide_clone(*source, live) {
                                    plan.call_moves.insert((index, operation), 1);
                                } else if pending_with_field.get(source) == Some(field_idx)
                                    && alias_facts.can_mutate_in_place(*source, live, &pending_with_field)
                                {
                                    plan.field_steals.insert((index, operation));
                                }
                            }
                        }
                        Op::Extract { source, .. }
                            if is_tracked(*source)
                                && owns_heap_container(&function.kinds[source.0])
                                && !live.contains(source)
                            => {
                                plan.call_moves.insert((index, operation), 1);
                            }
                        Op::MapPut { source, key, value, .. } => {
                            let mut mask = 0u64;
                            if is_tracked(*key)
                                && owns_heap_container(&function.kinds[key.0])
                                && !live.contains(key)
                                && key != source
                                && key != value
                            {
                                mask |= 1u64;
                            }
                            if is_tracked(*value)
                                && owns_heap_container(&function.kinds[value.0])
                                && !live.contains(value)
                                && value != source
                                && value != key
                            {
                                mask |= 2u64;
                            }
                            if mask != 0 {
                                plan.call_moves.insert((index, operation), mask);
                            }
                        }
                        Op::VecPush { source, value, .. } | Op::VecInsert { source, value, .. } => {
                            if is_tracked(*value)
                                && owns_heap_container(&function.kinds[value.0])
                                && !live.contains(value)
                                && value != source
                            {
                                plan.call_moves.insert((index, operation), 1);
                            }
                        }
                        Op::MapGet { source, key, .. } => {
                            if is_tracked(*source)
                                && !live.contains(source)
                                && source != key
                                && function.kinds[source.0]
                                    .map_parts()
                                    .is_ok_and(|(_, val_shape)| owns_heap_container(val_shape))
                            {
                                plan.call_moves.insert((index, operation), 1);
                            }
                        }
                        Op::Index { source, index: idx_reg, .. } => {
                            let elem_heap = match &function.kinds[source.0] {
                                ValueShape::Vector(elem)
                                | ValueShape::Array(elem, _)
                                | ValueShape::Slice(elem) => owns_heap_container(elem),
                                _ => false,
                            };
                            if elem_heap
                                && is_tracked(*source)
                                && !live.contains(source)
                                && source != idx_reg
                            {
                                plan.call_moves.insert((index, operation), 1);
                            }
                        }
                        _ => {}
                    }
                    for reg in operand_iter(op) {
                        pending_with_field.remove(&reg);
                    }
                    if let Op::WithField { source, index: field_idx, value, .. } = op {
                        if is_tracked(*source) && value != source && plan.updates.contains(&(index, operation)) {
                            pending_with_field.insert(*source, *field_idx);
                        }
                    }
                }
                live.extend(operand_iter(op).filter(|reg| is_tracked(*reg)));
            }
        }
        for ((block, _), edge) in &mut plan.phis {
            let group = &mut edge.assignments;
            // A register overwritten by a Phi contributes its old value to
            // the parallel group only. Self-edges must keep the original.
            let overwritten: HashSet<_> = group
                .iter()
                .filter(|phi| phi.source != phi.dest)
                .map(|phi| phi.dest)
                .collect();
            edge.requires_staging = group
                .iter()
                .any(|phi| phi.source != phi.dest && overwritten.contains(&phi.source));
            let mut readers = HashMap::new();
            for phi in group.iter() {
                *readers.entry(phi.source).or_insert(0usize) += 1;
            }
            for phi in group {
                if is_tracked(phi.source)
                    && phi.source != phi.dest
                    && readers[&phi.source] == 1
                    && (!live_out[*block].contains(&phi.source)
                        || overwritten.contains(&phi.source))
                {
                    phi.transfer = Transfer::Move;
                }
            }
        }
        Some(plan)
    }
}

#[derive(Default)]
struct BlockUses {
    defs: HashSet<Reg>,
    uses: HashSet<Reg>,
    exit: HashSet<Reg>,
    successors: Vec<usize>,
}

#[cfg(test)]
mod guard_tests{
    use super::*;
    use crate::nested::{BasicBlock,Block,Signature};
    fn block(operations:Vec<Op>,exit:Exit)->BasicBlock{BasicBlock{operations,exit:Some(exit),fault_target:None}}
    #[test]
    fn bounds_proof_crosses_single_predecessor_blocks_but_not_join(){
        let vector=ValueShape::Vector(Box::new(ValueShape::I64));
        let f=Function{
            name:"guard".into(),signature:Signature{parameters:vec![vector.clone(),ValueShape::U64,ValueShape::Bool],result:None},
            parameters:vec![Reg(0),Reg(1),Reg(2)],
            kinds:vec![vector,ValueShape::U64,ValueShape::Bool,ValueShape::U64,ValueShape::Bool,ValueShape::I64,ValueShape::I64,ValueShape::I64],
            blocks:vec![
                block(vec![Op::Len{dest:Reg(3),source:Reg(0)},Op::Binary{dest:Reg(4),op:nested::Binary::Less,left:Reg(1),right:Reg(3)}],Exit::Branch{condition:Reg(4),yes:Block(1),no:Block(4)}),
                block(vec![],Exit::Branch{condition:Reg(2),yes:Block(2),no:Block(3)}),
                block(vec![Op::Index{dest:Reg(5),source:Reg(0),index:Reg(1)}],Exit::Jump(Block(4))),
                block(vec![Op::Index{dest:Reg(6),source:Reg(0),index:Reg(1)}],Exit::Jump(Block(4))),
                block(vec![Op::Index{dest:Reg(7),source:Reg(0),index:Reg(1)}],Exit::ReturnUnit),
            ],
            captures:vec![],recoverable:false,file:None,locations:vec![],const_tables:vec![],borrowed_params:vec![],
        };
        let guards=guarded_indices(&f);
        assert_eq!(guards.get(&Reg(5)),Some(&Reg(3)));
        assert_eq!(guards.get(&Reg(6)),Some(&Reg(3)));
        assert!(!guards.contains_key(&Reg(7)));
    }
}
