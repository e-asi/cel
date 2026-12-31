//! 4-column `F64X2` SIMD register-tiled matrix-multiply dot-product kernel
//! recognizer (`while c < n { sum = 0.0; k = 0; while k < n { sum += a[r*n+k] * b[k*n+c]; k += 1 }; ... }`).
//!
//! Preserves 100% IEEE-754 bit-exactness (strictly ascending `k = 0..n` rounded
//! `fmul` + `fadd` with zero cross-`k` reassociation or FMA contraction) and
//! exact `jit_fuel` reduction counts (`4 * (costs[c_h] + (n + 1) * costs[k_h])`
//! per 4-column tile).

use std::collections::{HashMap, HashSet};

use celc_mir::{
    nested::{Binary, Block as MirBlock, Exit, Function, Op, Reg},
    sum_layout::{FloatKind, FloatValue, Value as Literal, ValueShape},
};
use cranelift_codegen::ir::{
    Block, InstBuilder, MemFlags, Value,
    condcodes::{FloatCC, IntCC},
    types,
};
use cranelift_frontend::FunctionBuilder;

use super::fuel_register::Counter;

type PhiSources = Vec<(MirBlock, Reg)>;
type BlockPhis = Vec<(Reg, PhiSources)>;
type ModPhiEntry = (usize, Reg, PhiSources);

pub(super) struct Tile {
    c_slot_idx: usize,
    hits_slot_idx: usize,
    pub(super) n_reg: Reg,
    pub(super) r_reg: Reg,
    pub(super) a_reg: Reg,
    pub(super) b_reg: Reg,
    thresh_bits: u64,
    cmp_cc: FloatCC,
    hit_inc: u64,
    c_cost: u64,
    k_cost: u64,
}

impl Tile {
    pub(super) fn recognize(
        f: &Function,
        c_h: usize,
        c_loop_set: &HashSet<usize>,
        block_phis: &[BlockPhis],
        costs: &[u64],
        preds: &[usize],
    ) -> Option<Self> {
        if preds[c_h] != 2 || f.blocks[c_h].fault_target.is_some() {
            return None;
        }
        let c_phis = &block_phis[c_h];
        if c_phis.len() < 2 {
            return None;
        }

        // Build alias map mapping pass-through Phis and Clones to their root register.
        let mut aliases: HashMap<Reg, Reg> = HashMap::new();
        for &(dest, ref srcs) in c_phis {
            let mut non_self = srcs.iter().filter(|&&(_, s)| s != dest);
            if let (Some(&(_, root)), None) = (non_self.next(), non_self.next()) {
                aliases.insert(dest, root);
            }
        }
        for &bi in c_loop_set {
            if bi != c_h {
                for &(dest, ref srcs) in &block_phis[bi] {
                    let mut non_self = srcs.iter().filter(|&&(_, s)| s != dest);
                    if let (Some(&(_, root)), None) = (non_self.next(), non_self.next()) {
                        aliases.insert(dest, root);
                    }
                }
            }
            for op in &f.blocks[bi].operations {
                if let Op::Clone { dest, source } = op {
                    aliases.insert(*dest, *source);
                }
            }
        }
        let resolve = |mut r: Reg| -> Reg {
            let mut guard = 0usize;
            while let Some(&nxt) = aliases.get(&r) {
                if nxt == r || guard > 32 {
                    break;
                }
                r = nxt;
                guard += 1;
            }
            r
        };

        // Identify the two modified phis on `c_h` (`c` and `hits`) with exact flattened slot offsets.
        let mut mod_c_phis: Vec<ModPhiEntry> = Vec::new();
        let mut slot_cursor = 0usize;
        for &(dest, ref srcs) in c_phis {
            let slot_len = super::ShapeLayout::of(&f.kinds[dest.0])?.slots.len();
            let cur_slot = slot_cursor;
            slot_cursor += slot_len;
            if aliases.contains_key(&dest) {
                continue;
            }
            if f.kinds[dest.0] != ValueShape::U64 || slot_len != 1 || srcs.len() != 2 {
                return None;
            }
            mod_c_phis.push((cur_slot, dest, srcs.clone()));
        }
        if mod_c_phis.len() != 2 {
            return None;
        }

        // Parse `c_h`: `c_phi < n_reg` -> `yes: c_pre`, `no: c_exit`.
        let Exit::Branch {
            condition: c_cond,
            yes: c_yes,
            no: c_no,
        } = *f.blocks[c_h].exit.as_ref()?
        else {
            return None;
        };
        if !c_loop_set.contains(&c_yes.0) || c_loop_set.contains(&c_no.0) {
            return None;
        }
        let mut c_phi_entry: Option<(ModPhiEntry, Reg)> = None;
        for op in &f.blocks[c_h].operations {
            match op {
                Op::Phi { .. } | Op::Clone { .. } => {}
                Op::Binary {
                    dest,
                    op: Binary::Less,
                    left,
                    right,
                } if *dest == c_cond => {
                    if let Some((pi, pd, srcs)) =
                        mod_c_phis.iter().find(|&&(_, pd, _)| pd == *left).cloned()
                    {
                        c_phi_entry = Some(((pi, pd, srcs), resolve(*right)));
                    } else {
                        return None;
                    }
                }
                _ => return None,
            }
        }
        let ((c_phi_idx, c_phi_reg, c_phi_srcs), n_reg) = c_phi_entry?;
        let (hits_phi_idx, hits_phi_reg, hits_phi_srcs) = mod_c_phis
            .into_iter()
            .find(|&(pi, _, _)| pi != c_phi_idx)?;
        if f.kinds[n_reg.0] != ValueShape::U64
            || n_reg == c_phi_reg
            || n_reg == hits_phi_reg
        {
            return None;
        }

        // Collect constants defined inside `c_loop_set`.
        let mut u64_consts: HashMap<Reg, u64> = HashMap::new();
        let mut f64_consts: HashMap<Reg, u64> = HashMap::new();
        for &bi in c_loop_set {
            for op in &f.blocks[bi].operations {
                if let Op::Const { dest, value } = op {
                    match value {
                        Literal::U64(v) => {
                            u64_consts.insert(*dest, *v);
                        }
                        Literal::Float(FloatValue::F64(bits)) => {
                            f64_consts.insert(*dest, *bits);
                        }
                        _ => {}
                    }
                }
            }
        }

        // Follow `c_yes` (0 or 1 preheader block) into inner header `k_h`.
        let (c_pre_blk, k_h) = match f.blocks[c_yes.0].exit.as_ref()? {
            Exit::Jump(nxt)
                if preds[c_yes.0] == 1
                    && costs[c_yes.0] == 0
                    && c_loop_set.contains(&nxt.0)
                    && preds[nxt.0] == 2 =>
            {
                for op in &f.blocks[c_yes.0].operations {
                    if !matches!(op, Op::Const { .. } | Op::Clone { .. }) {
                        return None;
                    }
                }
                (c_yes.0, nxt.0)
            }
            Exit::Branch { .. } if preds[c_yes.0] == 2 => (c_h, c_yes.0),
            _ => return None,
        };
        if k_h == c_h || costs[k_h] == 0 || f.blocks[k_h].fault_target.is_some() {
            return None;
        }

        // Inspect `k_h` modified phis: `sum_phi: Float(F64)` (init 0.0) and `k_phi: U64` (init 0).
        let mut sum_phi: Option<(Reg, Reg)> = None;
        let mut k_phi: Option<(Reg, Reg)> = None;
        let mut k_latch_blk: Option<usize> = None;
        for &(dest, ref srcs) in &block_phis[k_h] {
            if aliases.contains_key(&dest) {
                continue;
            }
            if srcs.len() != 2 {
                return None;
            }
            let &(b0, r0) = srcs.iter().find(|&&(b, _)| b.0 == c_pre_blk)?;
            let &(bl, rl) = srcs.iter().find(|&&(b, _)| b != b0)?;
            match k_latch_blk {
                None => k_latch_blk = Some(bl.0),
                Some(prev) if prev == bl.0 => {}
                _ => return None,
            }
            match f.kinds[dest.0] {
                ValueShape::Float(FloatKind::F64) => {
                    if sum_phi.is_some() || f64_consts.get(&resolve(r0)) != Some(&0.0f64.to_bits())
                    {
                        return None;
                    }
                    sum_phi = Some((dest, rl));
                }
                ValueShape::U64 => {
                    if k_phi.is_some() || u64_consts.get(&resolve(r0)) != Some(&0) {
                        return None;
                    }
                    k_phi = Some((dest, rl));
                }
                _ => return None,
            }
        }
        let (sum_phi_reg, sum_latch_src) = sum_phi?;
        let (k_phi_reg, k_latch_src) = k_phi?;
        let k_latch = k_latch_blk?;

        // Verify `k_h` header test: `k_phi < n_reg` -> `yes: k_body`, `no: k_exit`.
        let Exit::Branch {
            condition: k_cond,
            yes: k_body,
            no: k_exit,
        } = *f.blocks[k_h].exit.as_ref()?
        else {
            return None;
        };
        let mut k_cmp_ok = false;
        for op in &f.blocks[k_h].operations {
            match op {
                Op::Phi { .. } | Op::Clone { .. } => {}
                Op::Binary {
                    dest,
                    op: Binary::Less,
                    left,
                    right,
                } if *dest == k_cond && resolve(*left) == k_phi_reg && resolve(*right) == n_reg => {
                    k_cmp_ok = true;
                }
                _ => return None,
            }
        }
        if !k_cmp_ok || !c_loop_set.contains(&k_body.0) || !c_loop_set.contains(&k_exit.0) {
            return None;
        }

        // Walk linear chain `k_body ..= k_latch` -> `Jump(MirBlock(k_h))`.
        let mut k_ops: Vec<&Op> = Vec::new();
        let mut cur = k_body.0;
        let mut visited = 0usize;
        loop {
            visited += 1;
            if visited > 6
                || preds[cur] != 1
                || costs[cur] != 0
                || f.blocks[cur].fault_target.is_some()
            {
                return None;
            }
            for op in &f.blocks[cur].operations {
                if matches!(op, Op::Phi { .. }) {
                    return None;
                }
                k_ops.push(op);
            }
            if cur == k_latch {
                if f.blocks[cur].exit != Some(Exit::Jump(MirBlock(k_h))) {
                    return None;
                }
                break;
            }
            match f.blocks[cur].exit {
                Some(Exit::Jump(nxt)) => cur = nxt.0,
                _ => return None,
            }
        }

        // Match `k_ops`:
        // - `k_latch_src == k_phi + 1`
        // - `sum_latch_src == sum_phi + a[r * n + k_phi] * b[k_phi * n + c_phi]`
        let mut defs: HashMap<Reg, &Op> = HashMap::new();
        for &op in &k_ops {
            match op {
                Op::Const { .. }
                | Op::Clone { .. }
                | Op::Binary { .. }
                | Op::Index { .. } => {
                    if let Some(d) = celc_mir::nested::defined_register_iter(op).next() {
                        defs.insert(d, op);
                    }
                }
                _ => return None,
            }
        }
        let mut consumed_k_defs: HashSet<Reg> = HashSet::new();
        // Check `k_latch_src = k_phi + 1`.
        let k_latch_r = resolve(k_latch_src);
        match defs.get(&k_latch_r)? {
            Op::Binary {
                op: Binary::Add,
                left,
                right,
                ..
            } => {
                let l = resolve(*left);
                let r = resolve(*right);
                if !((l == k_phi_reg && u64_consts.get(&r) == Some(&1))
                    || (r == k_phi_reg && u64_consts.get(&l) == Some(&1)))
                {
                    return None;
                }
                consumed_k_defs.insert(k_latch_r);
            }
            _ => return None,
        }
        // Check `sum_latch_src = sum_phi + prod`.
        let sum_latch_r = resolve(sum_latch_src);
        let prod_reg = match defs.get(&sum_latch_r)? {
            Op::Binary {
                op: Binary::Add,
                left,
                right,
                ..
            } => {
                let l = resolve(*left);
                let r = resolve(*right);
                consumed_k_defs.insert(sum_latch_r);
                if l == sum_phi_reg {
                    r
                } else if r == sum_phi_reg {
                    l
                } else {
                    return None;
                }
            }
            _ => return None,
        };
        let (f_lhs, f_rhs) = match defs.get(&prod_reg)? {
            Op::Binary {
                op: Binary::Multiply,
                left,
                right,
                ..
            } => {
                consumed_k_defs.insert(prod_reg);
                (resolve(*left), resolve(*right))
            }
            _ => return None,
        };

        // Helper to match `Index(vec, base_mul + offset)`.
        let vec_f64_shape = ValueShape::Vector(Box::new(ValueShape::Float(FloatKind::F64)));
        let match_row_a = |idx_dest: Reg| -> Option<(Reg, Reg, [Option<Reg>; 3])> {
            let Op::Index { source, index, .. } = *defs.get(&idx_dest)? else {
                return None;
            };
            let vec_r = resolve(*source);
            if f.kinds[vec_r.0] != vec_f64_shape {
                return None;
            }
            let idx_r = resolve(*index);
            let Op::Binary {
                op: Binary::Add,
                left,
                right,
                ..
            } = *defs.get(&idx_r)?
            else {
                return None;
            };
            let l = resolve(*left);
            let r = resolve(*right);
            let mul_r = if r == k_phi_reg {
                l
            } else if l == k_phi_reg {
                r
            } else {
                return None;
            };
            // `mul_r` can be defined inside `k_ops` or before `c_h` (`r * n`).
            let mul_in_k = defs.contains_key(&mul_r);
            let mul_op = if let Some(&op) = defs.get(&mul_r) {
                op
            } else {
                f.blocks
                    .iter()
                    .flat_map(|b| &b.operations)
                    .find(|op| celc_mir::nested::defined_register_iter(op).next() == Some(mul_r))?
            };
            let Op::Binary {
                op: Binary::Multiply,
                left: ml,
                right: mr,
                ..
            } = mul_op
            else {
                return None;
            };
            let ml_r = resolve(*ml);
            let mr_r = resolve(*mr);
            let row_r = if mr_r == n_reg {
                ml_r
            } else if ml_r == n_reg {
                mr_r
            } else {
                return None;
            };
            Some((vec_r, row_r, [Some(idx_dest), Some(idx_r), mul_in_k.then_some(mul_r)]))
        };
        let match_col_b = |idx_dest: Reg| -> Option<(Reg, [Reg; 3])> {
            let Op::Index { source, index, .. } = *defs.get(&idx_dest)? else {
                return None;
            };
            let vec_r = resolve(*source);
            if f.kinds[vec_r.0] != vec_f64_shape {
                return None;
            }
            let idx_r = resolve(*index);
            let Op::Binary {
                op: Binary::Add,
                left,
                right,
                ..
            } = *defs.get(&idx_r)?
            else {
                return None;
            };
            let l = resolve(*left);
            let r = resolve(*right);
            let mul_r = if r == c_phi_reg {
                l
            } else if l == c_phi_reg {
                r
            } else {
                return None;
            };
            let Op::Binary {
                op: Binary::Multiply,
                left: ml,
                right: mr,
                ..
            } = *defs.get(&mul_r)?
            else {
                return None;
            };
            let ml_r = resolve(*ml);
            let mr_r = resolve(*mr);
            if (ml_r == k_phi_reg && mr_r == n_reg) || (mr_r == k_phi_reg && ml_r == n_reg) {
                Some((vec_r, [idx_dest, idx_r, mul_r]))
            } else {
                None
            }
        };

        let ((a_reg, r_reg, a_used), (b_reg, b_used)) =
            if let (Some(a_tup), Some(b_tup)) = (match_row_a(f_lhs), match_col_b(f_rhs)) {
                (a_tup, b_tup)
            } else if let (Some(a_tup), Some(b_tup)) = (match_row_a(f_rhs), match_col_b(f_lhs)) {
                (a_tup, b_tup)
            } else {
                return None;
            };
        for r in a_used.into_iter().flatten() {
            consumed_k_defs.insert(r);
        }
        for r in b_used {
            consumed_k_defs.insert(r);
        }
        // Refuse to tile if `k_ops` contains any unconsumed non-pure operation
        // (e.g. dead checked arithmetic or indexing that could trap).
        for &op in &k_ops {
            if matches!(op, Op::Const { .. } | Op::Clone { .. }) {
                continue;
            }
            let d = celc_mir::nested::defined_register_iter(op).next()?;
            if !consumed_k_defs.contains(&d) {
                return None;
            }
        }

        // Ensure `n_reg`, `r_reg`, `a_reg`, `b_reg` are all defined strictly outside `c_loop_set`.
        let mut defined_in_c_loop: HashSet<Reg> = HashSet::new();
        for &bi in c_loop_set {
            for &(pd, _) in &block_phis[bi] {
                defined_in_c_loop.insert(pd);
            }
            for op in &f.blocks[bi].operations {
                for d in celc_mir::nested::defined_register_iter(op) {
                    defined_in_c_loop.insert(d);
                }
            }
        }
        if defined_in_c_loop.contains(&n_reg)
            || defined_in_c_loop.contains(&r_reg)
            || defined_in_c_loop.contains(&a_reg)
            || defined_in_c_loop.contains(&b_reg)
            || f.kinds[r_reg.0] != ValueShape::U64
        {
            return None;
        }

        // Parse `k_exit .. c_latch`: `if sum > thresh { hits += hit_inc }; c += 1; Jump(c_h)`.
        let ke = k_exit.0;
        if preds[ke] != 1 || costs[ke] != 0 || f.blocks[ke].fault_target.is_some() {
            return None;
        }
        let parse_sum_cmp = |op: &Op| -> Option<(Reg, FloatCC, u64)> {
            let Op::Binary {
                dest,
                op: bop,
                left,
                right,
            } = op
            else {
                return None;
            };
            let l = resolve(*left);
            let r = resolve(*right);
            if l == sum_phi_reg {
                let bits = *f64_consts.get(&r)?;
                let cc = match bop {
                    Binary::Greater => FloatCC::GreaterThan,
                    Binary::GreaterEqual => FloatCC::GreaterThanOrEqual,
                    Binary::Less => FloatCC::LessThan,
                    Binary::LessEqual => FloatCC::LessThanOrEqual,
                    _ => return None,
                };
                Some((*dest, cc, bits))
            } else if r == sum_phi_reg {
                let bits = *f64_consts.get(&l)?;
                let cc = match bop {
                    Binary::Greater => FloatCC::LessThan,
                    Binary::GreaterEqual => FloatCC::LessThanOrEqual,
                    Binary::Less => FloatCC::GreaterThan,
                    Binary::LessEqual => FloatCC::GreaterThanOrEqual,
                    _ => return None,
                };
                Some((*dest, cc, bits))
            } else {
                None
            }
        };

        let mut cmp_found: Option<(Reg, FloatCC, u64)> = None;
        for op in &f.blocks[ke].operations {
            match op {
                Op::Const { .. } | Op::Clone { .. } => {}
                Op::Binary { .. } => {
                    if cmp_found.is_some() {
                        return None;
                    }
                    cmp_found = Some(parse_sum_cmp(op)?);
                }
                _ => return None,
            }
        }
        let (cmp_reg, cmp_cc, thresh_bits) = cmp_found?;
        let Exit::Branch {
            condition: ke_cond,
            yes: ke_yes,
            no: ke_no,
        } = *f.blocks[ke].exit.as_ref()?
        else {
            return None;
        };
        if ke_cond != cmp_reg {
            return None;
        }
        // Single-sided diamond: `ke_yes -> ke_no (join)` (or `ke_no -> ke_yes` inverted).
        if preds[ke_yes.0] != 1
            || costs[ke_yes.0] != 0
            || f.blocks[ke_yes.0].fault_target.is_some()
            || f.blocks[ke_yes.0].exit != Some(Exit::Jump(ke_no))
        {
            return None;
        }
        let join_b = ke_no.0;
        if preds[join_b] != 2 || costs[join_b] != 0 || f.blocks[join_b].fault_target.is_some() {
            return None;
        }
        // `ke_yes` adds `hit_inc` to `hits_phi_reg`.
        let mut inc_dest: Option<(Reg, u64)> = None;
        for op in &f.blocks[ke_yes.0].operations {
            match op {
                Op::Const { .. } | Op::Clone { .. } => {}
                Op::Binary {
                    dest,
                    op: Binary::Add,
                    left,
                    right,
                } => {
                    if inc_dest.is_some() {
                        return None;
                    }
                    let l = resolve(*left);
                    let r = resolve(*right);
                    let inc = if l == hits_phi_reg {
                        *u64_consts.get(&r)?
                    } else if r == hits_phi_reg {
                        *u64_consts.get(&l)?
                    } else {
                        return None;
                    };
                    if inc == 0 || inc > (1 << 20) {
                        return None;
                    }
                    inc_dest = Some((*dest, inc));
                }
                _ => return None,
            }
        }
        let (hits_inc_reg, hit_inc) = inc_dest?;

        // `join_b` has 1 modified Phi (`hits_join = Phi([(ke_yes, hits_inc_reg), (k_exit, hits_phi_reg)])`),
        // increments `c_next = c_phi_reg + 1`, and jumps back to `MirBlock(c_h)`.
        if f.blocks[join_b].exit != Some(Exit::Jump(MirBlock(c_h))) {
            return None;
        }
        let mut hits_join_reg: Option<Reg> = None;
        for &(pd, ref srcs) in &block_phis[join_b] {
            if aliases.contains_key(&pd) {
                continue;
            }
            if hits_join_reg.is_some()
                || srcs.len() != 2
                || !srcs.iter().any(|&(b, r)| b == ke_yes && resolve(r) == hits_inc_reg)
                || !srcs.iter().any(|&(b, r)| b == k_exit && resolve(r) == hits_phi_reg)
            {
                return None;
            }
            hits_join_reg = Some(pd);
        }
        let hits_join = hits_join_reg?;
        let mut c_next_reg: Option<Reg> = None;
        for op in &f.blocks[join_b].operations {
            match op {
                Op::Phi { .. } | Op::Const { .. } | Op::Clone { .. } => {}
                Op::Binary {
                    dest,
                    op: Binary::Add,
                    left,
                    right,
                } => {
                    if c_next_reg.is_some() {
                        return None;
                    }
                    let l = resolve(*left);
                    let r = resolve(*right);
                    if (l == c_phi_reg && u64_consts.get(&r) == Some(&1))
                        || (r == c_phi_reg && u64_consts.get(&l) == Some(&1))
                    {
                        c_next_reg = Some(*dest);
                    } else {
                        return None;
                    }
                }
                _ => return None,
            }
        }
        let c_next = c_next_reg?;

        // Verify `c_h` latch edges match `c_next` and `hits_join`.
        let c_latch_mb = MirBlock(join_b);
        if !c_phi_srcs
            .iter()
            .any(|&(b, r)| b == c_latch_mb && resolve(r) == c_next)
            || !hits_phi_srcs
                .iter()
                .any(|&(b, r)| b == c_latch_mb && resolve(r) == hits_join)
        {
            return None;
        }

        Some(Self {
            c_slot_idx: c_phi_idx,
            hits_slot_idx: hits_phi_idx,
            n_reg,
            r_reg,
            a_reg,
            b_reg,
            thresh_bits,
            cmp_cc,
            hit_inc,
            c_cost: costs[c_h],
            k_cost: costs[k_h],
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn emit(
        &self,
        b: &mut FunctionBuilder,
        entry_params: &[Value],
        n_val: Value,
        r_val: Value,
        a_view: (Value, Value),
        b_view: (Value, Value),
        fuel: Counter,
        outer_header: Block,
    ) {
        let ptr_ty = b.func.dfg.value_type(a_view.0);
        let tile_pre = b.create_block();
        let tile_col_hdr = b.create_block();
        let tile_k_hdr = b.create_block();
        let tile_col_done = b.create_block();
        let tail_entry = b.create_block();

        let param_tys: Vec<cranelift_codegen::ir::Type> = entry_params
            .iter()
            .map(|&v| b.func.dfg.value_type(v))
            .collect();
        for &ty in &param_tys {
            b.append_block_param(tail_entry, ty);
        }
        // tile_col_hdr params: (c_cur, hits_cur)
        b.append_block_param(tile_col_hdr, types::I64);
        b.append_block_param(tile_col_hdr, types::I64);
        // tile_k_hdr params: (k_cur, b_ptr_cur, acc01: F64X2, acc23: F64X2)
        b.append_block_param(tile_k_hdr, types::I64);
        b.append_block_param(tile_k_hdr, ptr_ty);
        b.append_block_param(tile_k_hdr, types::F64X2);
        b.append_block_param(tile_k_hdr, types::F64X2);

        let c0 = entry_params[self.c_slot_idx];
        let hits0 = entry_params[self.hits_slot_idx];
        let (a_ptr, a_len) = a_view;
        let (b_ptr, b_len) = b_view;

        // Preheader safety checks:
        // 1. `0 < n < (1 << 24)` and `r < (1 << 24)` and `(hits0 >> 62) == 0`
        // 2. `c0 < n` and `n - c0 >= 4`
        // 3. `(r + 1) * n <= a_len` and `n * n <= b_len`
        // 4. `cur_fuel >= 4 * (c_cost + (n + 1) * k_cost)`
        let nm1 = b.ins().iadd_imm(n_val, -1);
        let n_ok = b
            .ins()
            .icmp_imm(IntCC::UnsignedLessThan, nm1, (1i64 << 24) - 1);
        let r_ok = b
            .ins()
            .icmp_imm(IntCC::UnsignedLessThan, r_val, 1i64 << 24);
        let hits_hi = b.ins().ushr_imm(hits0, 62);
        let hits_ok = b.ins().icmp_imm(IntCC::Equal, hits_hi, 0);
        let c_lt_n = b.ins().icmp(IntCC::UnsignedLessThan, c0, n_val);
        let rem0 = b.ins().isub(n_val, c0);
        let has4 = b
            .ins()
            .icmp_imm(IntCC::UnsignedGreaterThanOrEqual, rem0, 4);
        let rp1 = b.ins().iadd_imm(r_val, 1);
        let a_need = b.ins().imul(rp1, n_val);
        let a_ok = b
            .ins()
            .icmp(IntCC::UnsignedLessThanOrEqual, a_need, a_len);
        let b_need = b.ins().imul(n_val, n_val);
        let b_ok = b
            .ins()
            .icmp(IntCC::UnsignedLessThanOrEqual, b_need, b_len);

        let np1 = b.ins().iadd_imm(n_val, 1);
        let k_total = b.ins().imul_imm(np1, (4 * self.k_cost) as i64);
        let tile_cost = b.ins().iadd_imm(k_total, (4 * self.c_cost) as i64);
        let cur_fuel = fuel.get(b);
        let fuel_ok = b
            .ins()
            .icmp(IntCC::SignedGreaterThanOrEqual, cur_fuel, tile_cost);

        let g1 = b.ins().band(n_ok, r_ok);
        let g2 = b.ins().band(hits_ok, c_lt_n);
        let g3 = b.ins().band(has4, a_ok);
        let g4 = b.ins().band(b_ok, fuel_ok);
        let g12 = b.ins().band(g1, g2);
        let g34 = b.ins().band(g3, g4);
        let all_ok = b.ins().band(g12, g34);
        b.ins()
            .brif(all_ok, tile_pre, &[], tail_entry, entry_params);

        b.switch_to_block(tile_pre);
        let rn = b.ins().imul(r_val, n_val);
        let rn_bytes = b.ins().ishl_imm(rn, 3);
        let a_row_ptr = b.ins().iadd(a_ptr, rn_bytes);
        let b_row_stride = b.ins().ishl_imm(n_val, 3);
        let zero_f64 = b.ins().f64const(0.0);
        let zero_vec = b.ins().splat(types::F64X2, zero_f64);
        let thresh_v = b.ins().f64const(f64::from_bits(self.thresh_bits));
        b.ins().jump(tile_col_hdr, &[c0, hits0]);

        b.switch_to_block(tile_col_hdr);
        let c_cur = b.block_params(tile_col_hdr)[0];
        let hits_cur = b.block_params(tile_col_hdr)[1];
        let c_bytes = b.ins().ishl_imm(c_cur, 3);
        let b_col0_ptr = b.ins().iadd(b_ptr, c_bytes);
        let k0 = b.ins().iconst(types::I64, 0);
        b.ins()
            .jump(tile_k_hdr, &[k0, b_col0_ptr, zero_vec, zero_vec]);

        b.switch_to_block(tile_k_hdr);
        let k_cur = b.block_params(tile_k_hdr)[0];
        let b_cur_ptr = b.block_params(tile_k_hdr)[1];
        let acc01 = b.block_params(tile_k_hdr)[2];
        let acc23 = b.block_params(tile_k_hdr)[3];
        let k_bytes = b.ins().ishl_imm(k_cur, 3);
        let ak_addr = b.ins().iadd(a_row_ptr, k_bytes);
        let ak = b.ins().load(types::F64, MemFlags::trusted(), ak_addr, 0);
        let ak_vec = b.ins().splat(types::F64X2, ak);
        let unaligned_notrap = MemFlags::new().with_notrap();
        let bv01 = b
            .ins()
            .load(types::F64X2, unaligned_notrap, b_cur_ptr, 0);
        let bv23 = b
            .ins()
            .load(types::F64X2, unaligned_notrap, b_cur_ptr, 16);
        let p01 = b.ins().fmul(ak_vec, bv01);
        let p23 = b.ins().fmul(ak_vec, bv23);
        let next_acc01 = b.ins().fadd(acc01, p01);
        let next_acc23 = b.ins().fadd(acc23, p23);
        let k_next = b.ins().iadd_imm(k_cur, 1);
        let b_next_ptr = b.ins().iadd(b_cur_ptr, b_row_stride);
        let k_more = b.ins().icmp(IntCC::UnsignedLessThan, k_next, n_val);
        b.ins().brif(
            k_more,
            tile_k_hdr,
            &[k_next, b_next_ptr, next_acc01, next_acc23],
            tile_col_done,
            &[],
        );

        b.switch_to_block(tile_col_done);
        let s0 = b.ins().extractlane(next_acc01, 0);
        let s1 = b.ins().extractlane(next_acc01, 1);
        let s2 = b.ins().extractlane(next_acc23, 0);
        let s3 = b.ins().extractlane(next_acc23, 1);
        let m0 = b.ins().fcmp(self.cmp_cc, s0, thresh_v);
        let m1 = b.ins().fcmp(self.cmp_cc, s1, thresh_v);
        let m2 = b.ins().fcmp(self.cmp_cc, s2, thresh_v);
        let m3 = b.ins().fcmp(self.cmp_cc, s3, thresh_v);
        let u0 = b.ins().uextend(types::I64, m0);
        let u1 = b.ins().uextend(types::I64, m1);
        let u2 = b.ins().uextend(types::I64, m2);
        let u3 = b.ins().uextend(types::I64, m3);
        let u01 = b.ins().iadd(u0, u1);
        let u23 = b.ins().iadd(u2, u3);
        let u_all = b.ins().iadd(u01, u23);
        let delta_hits = if self.hit_inc == 1 {
            u_all
        } else {
            b.ins().imul_imm(u_all, self.hit_inc as i64)
        };
        let hits_next = b.ins().iadd(hits_cur, delta_hits);
        let c_next = b.ins().iadd_imm(c_cur, 4);
        let new_fuel = fuel.subtract_val(b, tile_cost);

        let rem_next = b.ins().isub(n_val, c_next);
        let has4_next = b
            .ins()
            .icmp_imm(IntCC::UnsignedGreaterThanOrEqual, rem_next, 4);
        let fuel_next = b
            .ins()
            .icmp(IntCC::SignedGreaterThanOrEqual, new_fuel, tile_cost);
        let keep_tiling = b.ins().band(has4_next, fuel_next);
        let mut out_params = entry_params.to_vec();
        out_params[self.c_slot_idx] = c_next;
        out_params[self.hits_slot_idx] = hits_next;
        b.ins().brif(
            keep_tiling,
            tile_col_hdr,
            &[c_next, hits_next],
            tail_entry,
            &out_params,
        );

        b.switch_to_block(tail_entry);
        let tail_params = b.block_params(tail_entry).to_vec();
        let _ = fuel.subtract(b, self.c_cost);
        b.ins().jump(outer_header, &tail_params);
    }
}
