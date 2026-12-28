//! Fully initialized scalar loops. A guard at each loop header covers the
//! longest forward path to the next header. Every taken block still debits its
//! own work and observes cancellation at its original boundaries.
use super::*;

fn targets(exit: &Exit) -> impl Iterator<Item = usize> {
    let edges = match exit {
        Exit::Jump(to) => [Some(to.0), None],
        Exit::Branch { yes, no, .. } => [Some(yes.0), Some(no.0)],
        _ => [None, None],
    };
    edges.into_iter().flatten()
}

struct Region {
    header: Vec<bool>,
    active: Vec<bool>,
    order: Vec<usize>,
    bound: Vec<i64>,
    carries: Vec<Charge>,
    used_slots: Vec<bool>,
    written_slots: Vec<bool>,
}
impl Region {
    fn plan(
        f: &Function,
        plans: &[Option<LoopBlock>],
        indices: &[Option<usize>],
        register_count: usize,
        reductions: &[u64],
    ) -> Option<Self> {
        // Bound code duplication and the number of native values live at entry.
        if register_count > 64 || f.blocks.iter().map(|b| b.operations.len()).sum::<usize>() > 128 {
            return None;
        }
        // Compute reverse post-order explicitly rather than assuming MIR block
        // indices are already topologically ordered.
        let mut seen = vec![false; f.blocks.len()];
        let mut order = Vec::with_capacity(f.blocks.len());
        let mut pending = vec![(0usize, false)];
        while let Some((i, exiting)) = pending.pop() {
            if exiting {
                order.push(i);
                continue;
            }
            if std::mem::replace(&mut seen[i], true) {
                continue;
            }
            pending.push((i, true));
            match f.blocks[i].exit {
                Some(Exit::Jump(t)) => pending.push((t.0, false)),
                Some(Exit::Branch { yes, no, .. }) => {
                    pending.push((no.0, false));
                    pending.push((yes.0, false));
                }
                _ => {}
            }
        }
        order.reverse();
        let mut position = vec![usize::MAX; f.blocks.len()];
        for (pos, &i) in order.iter().enumerate() {
            position[i] = pos;
        }
        let eligible = |i: usize| {
            position[i] != usize::MAX
                && plans[i]
                    .as_ref()
                    .is_some_and(|p| !p.precise && f.blocks[i].operations.len() - p.phis <= 32)
        };
        let mut header = vec![false; plans.len()];
        for &i in order.iter().filter(|&&i| eligible(i)) {
            for j in targets(f.blocks[i].exit.as_ref().unwrap()) {
                if position[j] <= position[i] && eligible(j) {
                    header[j] = true;
                }
            }
        }
        if !header.iter().any(|&h| h) {
            return None;
        }
        let mut active = header.clone();
        for &i in &order {
            if active[i] {
                for j in targets(f.blocks[i].exit.as_ref().unwrap()) {
                    if eligible(j) {
                        active[j] = true;
                    }
                }
            }
        }
        // Bound the maximum forward reduction cost from each active block to the
        // next header. Any funded header has cost >= 1.
        let mut bound = vec![0i64; plans.len()];
        for &i in order.iter().rev().filter(|&&i| active[i]) {
            let block = &f.blocks[i];
            let tail = targets(block.exit.as_ref().unwrap())
                .filter(|&j| !header[j])
                .map(|j| bound[j])
                .max()
                .unwrap_or(0);
            bound[i] = (reductions[i] as i64) + tail;
        }
        for i in (0..plans.len()).filter(|&i| header[i]) {
            if bound[i] <= 0 {
                return None;
            }
        }
        // All non-backedge predecessors since a header appear earlier in RPO.
        // Carry their common pending reduction without touching the counter.
        // Settle the difference on the incoming edge. At headers and exits settle in full.
        let mut carries = vec![None::<Charge>; plans.len()];
        for &i in order.iter().filter(|&&i| active[i]) {
            let block = &f.blocks[i];
            let cost = BatchCost {
                reduction: reductions[i],
            };
            let total = carries[i].unwrap_or_default().add(cost.entry());
            for j in targets(block.exit.as_ref().unwrap()).filter(|&j| active[j] && !header[j]) {
                carries[j] = Some(carries[j].map_or(total, |prior| prior.min(total)));
            }
        }
        let mut used_slots = vec![false; register_count];
        let mut written_slots = vec![false; register_count];
        for (_, block) in f.blocks.iter().enumerate().filter(|(i, _)| active[*i]) {
            for op in &block.operations {
                for reg in defined_register_iter(op) {
                    if let Some(slot) = indices[reg.0] {
                        used_slots[slot] = true;
                        written_slots[slot] = true;
                    }
                }
                for reg in operand_iter(op) {
                    if let Some(slot) = indices[reg.0] {
                        used_slots[slot] = true;
                    }
                }
            }
            if let Some(Exit::Branch { condition, .. }) = block.exit {
                if let Some(slot) = indices[condition.0] {
                    used_slots[slot] = true;
                }
            }
        }
        Some(Self {
            header,
            active,
            order,
            bound,
            carries: carries.into_iter().map(Option::unwrap_or_default).collect(),
            used_slots,
            written_slots,
        })
    }
}

/// Tree representation of an acyclic pure-scalar if/else-if/else diamond inside
/// a funded loop that can be lowered branchlessly with `select` (`cmov`).
enum DiamondNode {
    Leaf {
        pred: usize,
    },
    Jump {
        block: usize,
        next: Box<DiamondNode>,
    },
    Branch {
        block: usize,
        cond: Reg,
        yes: Box<DiamondNode>,
        no: Box<DiamondNode>,
    },
}

struct Diamond {
    join: usize,
    yes: DiamondNode,
    no: DiamondNode,
}

fn diamonds_disabled() -> bool {
    static DISABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *DISABLED.get_or_init(|| {
        std::env::var("CEL_NO_JIT_DIAMONDS")
            .ok()
            .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
    })
}

fn diamond_op_ok(f: &Function, op: &Op, file: RegisterFile<'_>) -> bool {
    match op {
        Op::Const { dest, value } => {
            Payload::from_shape(&f.kinds[dest.0]).is_some() && literal_bits(value).is_some()
        }
        Op::Clone { dest, source } => {
            Payload::from_shape(&f.kinds[dest.0]).is_some()
                && Payload::from_shape(&f.kinds[source.0]).is_some()
        }
        Op::Equal { left, right, .. } => {
            Payload::from_shape(&f.kinds[left.0]).is_some()
                && Payload::from_shape(&f.kinds[right.0]).is_some()
                && !matches!(f.kinds[left.0], ValueShape::Float(_))
        }
        Op::Unary { dest, op, value } => match op {
            Unary::Not => matches!(f.kinds[value.0], ValueShape::Bool),
            Unary::IntCast => matches!(
                (&f.kinds[value.0], &f.kinds[dest.0]),
                (
                    ValueShape::I64 | ValueShape::U64,
                    ValueShape::I64 | ValueShape::U64
                )
            ),
            Unary::ToU64Bits => {
                matches!(f.kinds[value.0], ValueShape::I64 | ValueShape::U64)
                    && f.kinds[dest.0] == ValueShape::U64
            }
            Unary::BitNot => matches!(f.kinds[value.0], ValueShape::I64 | ValueShape::U64),
            _ => false,
        },
        Op::Binary {
            op, left, right, ..
        } => match f.kinds[left.0] {
            ValueShape::I64 | ValueShape::U64 => match op {
                Binary::Add
                | Binary::Subtract
                | Binary::Multiply
                | Binary::Bits(Bitwise::And | Bitwise::Or | Bitwise::Xor)
                | Binary::Less
                | Binary::LessEqual
                | Binary::Greater
                | Binary::GreaterEqual
                | Binary::NotEqual => true,
                Binary::Divide | Binary::Remainder => {
                    matches!(f.kinds[left.0], ValueShape::U64)
                        && file
                            .const_rhs(*right, &Cache::Loop)
                            .is_some_and(|d| d > 0)
                }
                Binary::Bits(Bitwise::Left | Bitwise::Right) => file
                    .const_rhs(*right, &Cache::Loop)
                    .is_some_and(|s| s < 64),
            },
            ValueShape::Bool => matches!(op, Binary::NotEqual),
            ValueShape::Char => matches!(
                op,
                Binary::Less
                    | Binary::LessEqual
                    | Binary::Greater
                    | Binary::GreaterEqual
                    | Binary::NotEqual
            ),
            _ => false,
        },
        _ => false,
    }
}

fn plan_diamond(
    f: &Function,
    root: usize,
    yes: usize,
    no: usize,
    active: &[bool],
    header: &[bool],
    plans: &[Option<LoopBlock>],
    preds: &[usize],
    file: RegisterFile<'_>,
    skipped: &[bool],
) -> Option<(Diamond, Vec<usize>)> {
    if yes == no {
        return None;
    }
    // Find the first common reachable active non-header block from `yes` and `no`.
    let mut yes_reach = vec![false; f.blocks.len()];
    let mut q = std::collections::VecDeque::new();
    let mut visited = 0usize;
    if active[yes] && !header[yes] {
        yes_reach[yes] = true;
        q.push_back(yes);
    }
    while let Some(b) = q.pop_front() {
        visited += 1;
        if visited > 16 {
            break;
        }
        if let Some(exit) = &f.blocks[b].exit {
            for next in targets(exit) {
                if next != root && active[next] && !header[next] && !yes_reach[next] {
                    yes_reach[next] = true;
                    q.push_back(next);
                }
            }
        }
    }
    let mut join = None;
    let mut no_seen = vec![false; f.blocks.len()];
    q.clear();
    visited = 0;
    if active[no] && !header[no] {
        no_seen[no] = true;
        q.push_back(no);
    }
    while let Some(b) = q.pop_front() {
        if yes_reach[b] {
            join = Some(b);
            break;
        }
        visited += 1;
        if visited > 16 {
            break;
        }
        if let Some(exit) = &f.blocks[b].exit {
            for next in targets(exit) {
                if next != root && active[next] && !header[next] && !no_seen[next] {
                    no_seen[next] = true;
                    q.push_back(next);
                }
            }
        }
    }
    let join = join?;
    if !active[join]
        || header[join]
        || skipped[join]
        || plans[join]
            .as_ref()
            .and_then(|p| p.view_phi_preds.as_ref())
            .is_some()
    {
        return None;
    }

    #[allow(clippy::too_many_arguments)]
    fn build_node(
        f: &Function,
        pred: usize,
        b: usize,
        join: usize,
        active: &[bool],
        header: &[bool],
        plans: &[Option<LoopBlock>],
        preds: &[usize],
        file: RegisterFile<'_>,
        skipped: &[bool],
        interior: &mut Vec<usize>,
        leaf_preds: &mut Vec<usize>,
        total_ops: &mut usize,
    ) -> Option<DiamondNode> {
        if b == join {
            leaf_preds.push(pred);
            return Some(DiamondNode::Leaf { pred });
        }
        if !active[b]
            || header[b]
            || skipped[b]
            || preds[b] != 1
            || interior.contains(&b)
            || interior.len() >= 12
        {
            return None;
        }
        let plan = plans[b].as_ref()?;
        if plan.phis != 0 || plan.view_phi_preds.is_some() {
            return None;
        }
        let ops = &f.blocks[b].operations;
        *total_ops += ops.len();
        if *total_ops > 24 || !ops.iter().all(|op| diamond_op_ok(f, op, file)) {
            return None;
        }
        interior.push(b);
        match f.blocks[b].exit.as_ref()? {
            Exit::Jump(to) => {
                let next = build_node(
                    f, b, to.0, join, active, header, plans, preds, file, skipped, interior,
                    leaf_preds, total_ops,
                )?;
                Some(DiamondNode::Jump {
                    block: b,
                    next: Box::new(next),
                })
            }
            Exit::Branch {
                condition,
                yes,
                no,
            } => {
                let y = build_node(
                    f, b, yes.0, join, active, header, plans, preds, file, skipped, interior,
                    leaf_preds, total_ops,
                )?;
                let n = build_node(
                    f, b, no.0, join, active, header, plans, preds, file, skipped, interior,
                    leaf_preds, total_ops,
                )?;
                Some(DiamondNode::Branch {
                    block: b,
                    cond: *condition,
                    yes: Box::new(y),
                    no: Box::new(n),
                })
            }
            _ => None,
        }
    }

    let mut interior = Vec::new();
    let mut leaf_preds = Vec::new();
    let mut total_ops = 0usize;
    let yes_node = build_node(
        f,
        root,
        yes,
        join,
        active,
        header,
        plans,
        preds,
        file,
        skipped,
        &mut interior,
        &mut leaf_preds,
        &mut total_ops,
    )?;
    let no_node = build_node(
        f,
        root,
        no,
        join,
        active,
        header,
        plans,
        preds,
        file,
        skipped,
        &mut interior,
        &mut leaf_preds,
        &mut total_ops,
    )?;
    if interior.is_empty() {
        return None;
    }

    // Verify all join Phis are scalar and cover every leaf predecessor.
    let join_phis = plans[join].as_ref()?.phis;
    for op in &f.blocks[join].operations[..join_phis] {
        if !is_scalar_phi(f, op) {
            return None;
        }
        let Op::Phi { sources, .. } = op else {
            return None;
        };
        for &pred in &leaf_preds {
            if !sources.iter().any(|(p, _)| p.0 == pred) {
                return None;
            }
        }
    }

    // Ensure no register defined inside the diamond escapes except via join Phis.
    let mut defined_in_diamond = vec![false; f.kinds.len()];
    for &b in &interior {
        for op in &f.blocks[b].operations {
            for reg in defined_register_iter(op) {
                defined_in_diamond[reg.0] = true;
            }
        }
    }
    let mut in_interior = vec![false; f.blocks.len()];
    for &b in &interior {
        in_interior[b] = true;
    }
    for (bi, blk) in f.blocks.iter().enumerate() {
        if in_interior[bi] {
            continue;
        }
        let skip_ops = if bi == join { join_phis } else { 0 };
        for op in &blk.operations[skip_ops..] {
            for reg in operand_iter(op) {
                if defined_in_diamond[reg.0] {
                    return None;
                }
            }
        }
        if let Some(Exit::Branch { condition, .. }) = blk.exit {
            if defined_in_diamond[condition.0] {
                return None;
            }
        }
        if let Some(Exit::Return(reg)) = blk.exit {
            if defined_in_diamond[reg.0] {
                return None;
            }
        }
        if let Some(Exit::ReturnCaptured { reply, values }) = &blk.exit {
            if reply.is_some_and(|r| defined_in_diamond[r.0])
                || values.iter().any(|r| defined_in_diamond[r.0])
            {
                return None;
            }
        }
    }

    Some((
        Diamond {
            join,
            yes: yes_node,
            no: no_node,
        },
        interior,
    ))
}

fn read_diamond_reg(
    b: &mut FunctionBuilder,
    file: RegisterFile<'_>,
    local_vals: &HashMap<Reg, V>,
    reg: Reg,
) -> V {
    local_vals
        .get(&reg)
        .copied()
        .unwrap_or_else(|| file.read(b, reg, &Cache::Loop))
}

#[allow(clippy::too_many_arguments)]
fn emit_diamond_block_ops(
    b: &mut FunctionBuilder,
    f: &Function,
    file: RegisterFile<'_>,
    dummy_fault: Block,
    block_id: usize,
    taken: V,
    local_vals: &mut HashMap<Reg, V>,
    any_ov: &mut Option<V>,
) -> Result<(), String> {
    let mut cache = Cache::Loop;
    for op in &f.blocks[block_id].operations {
        let (dest, val) = match op {
            Op::Const { dest, value } => (
                *dest,
                b.ins()
                    .iconst(types::I64, literal_bits(value).unwrap() as i64),
            ),
            Op::Clone { dest, source } => (*dest, read_diamond_reg(b, file, local_vals, *source)),
            Op::Equal { dest, left, right } => {
                let x = read_diamond_reg(b, file, local_vals, *left);
                let y = read_diamond_reg(b, file, local_vals, *right);
                let eq = b.ins().icmp(IntCC::Equal, x, y);
                (*dest, b.ins().uextend(types::I64, eq))
            }
            Op::Unary { dest, op, value } => {
                let x = read_diamond_reg(b, file, local_vals, *value);
                let v = match op {
                    Unary::Not => b.ins().bxor_imm(x, 1),
                    Unary::IntCast | Unary::ToU64Bits => x,
                    Unary::BitNot => b.ins().bnot(x),
                    _ => return Err("unsupported unary op in funded diamond".into()),
                };
                (*dest, v)
            }
            Op::Binary {
                dest,
                op,
                left,
                right,
            } => {
                let x = read_diamond_reg(b, file, local_vals, *left);
                let y = read_diamond_reg(b, file, local_vals, *right);
                let shape = &f.kinds[left.0];
                let v = match shape {
                    ValueShape::Bool => {
                        let ne = b.ins().icmp(IntCC::NotEqual, x, y);
                        b.ins().uextend(types::I64, ne)
                    }
                    ValueShape::Char => {
                        let cc = match op {
                            Binary::Less => IntCC::UnsignedLessThan,
                            Binary::LessEqual => IntCC::UnsignedLessThanOrEqual,
                            Binary::Greater => IntCC::UnsignedGreaterThan,
                            Binary::GreaterEqual => IntCC::UnsignedGreaterThanOrEqual,
                            Binary::NotEqual => IntCC::NotEqual,
                            _ => return Err("unsupported char op in funded diamond".into()),
                        };
                        let c = b.ins().icmp(cc, x, y);
                        b.ins().uextend(types::I64, c)
                    }
                    ValueShape::I64 | ValueShape::U64 => {
                        let signed = matches!(shape, ValueShape::I64);
                        match op {
                            Binary::Add | Binary::Subtract | Binary::Multiply => {
                                let (res, ov) = match (op, signed) {
                                    (Binary::Add, true) => b.ins().sadd_overflow(x, y),
                                    (Binary::Add, false) => b.ins().uadd_overflow(x, y),
                                    (Binary::Subtract, true) => b.ins().ssub_overflow(x, y),
                                    (Binary::Subtract, false) => b.ins().usub_overflow(x, y),
                                    (Binary::Multiply, true) => b.ins().smul_overflow(x, y),
                                    (Binary::Multiply, false) => b.ins().umul_overflow(x, y),
                                    _ => return Err("unsupported arith op in funded diamond".into()),
                                };
                                let bad = b.ins().band(taken, ov);
                                *any_ov = Some(match *any_ov {
                                    Some(prev) => b.ins().bor(prev, bad),
                                    None => bad,
                                });
                                res
                            }
                            _ => {
                                let rhs_const = file.const_rhs(*right, &cache);
                                let res = crate::cranelift_jit::lower_int_binary(
                                    b,
                                    *op,
                                    signed,
                                    x,
                                    y,
                                    rhs_const,
                                    dummy_fault,
                                )?;
                                if b.func.dfg.value_type(res) == types::I64 {
                                    res
                                } else {
                                    b.ins().uextend(types::I64, res)
                                }
                            }
                        }
                    }
                    _ => return Err("unsupported binary shape in funded diamond".into()),
                };
                (*dest, v)
            }
            _ => return Err("unsupported op in funded diamond".into()),
        };
        local_vals.insert(dest, val);
        if let Some(idx) = file.indices[dest.0] {
            if file.slots[idx].literal.is_none() {
                let prev_v = file.read(b, dest, &cache);
                let committed = b.ins().select(taken, val, prev_v);
                file.write(b, dest, committed, &mut cache);
            }
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn emit_diamond_node(
    b: &mut FunctionBuilder,
    f: &Function,
    file: RegisterFile<'_>,
    dummy_fault: Block,
    node: &DiamondNode,
    taken: V,
    local_vals: &mut HashMap<Reg, V>,
    any_ov: &mut Option<V>,
) -> Result<(), String> {
    match node {
        DiamondNode::Leaf { .. } => Ok(()),
        DiamondNode::Jump { block, next } => {
            emit_diamond_block_ops(b, f, file, dummy_fault, *block, taken, local_vals, any_ov)?;
            emit_diamond_node(b, f, file, dummy_fault, next, taken, local_vals, any_ov)
        }
        DiamondNode::Branch {
            block,
            cond,
            yes,
            no,
        } => {
            emit_diamond_block_ops(b, f, file, dummy_fault, *block, taken, local_vals, any_ov)?;
            let c_val = read_diamond_reg(b, file, local_vals, *cond);
            let c = b.ins().icmp_imm(IntCC::NotEqual, c_val, 0);
            let taken_yes = b.ins().band(taken, c);
            let not_c = b.ins().bxor_imm(c, 1);
            let taken_no = b.ins().band(taken, not_c);
            emit_diamond_node(b, f, file, dummy_fault, yes, taken_yes, local_vals, any_ov)?;
            emit_diamond_node(b, f, file, dummy_fault, no, taken_no, local_vals, any_ov)
        }
    }
}

enum CostVal {
    Const(i64),
    Dyn(V),
}

fn eval_diamond_cost(
    b: &mut FunctionBuilder,
    file: RegisterFile<'_>,
    local_vals: &HashMap<Reg, V>,
    reductions: &[u64],
    node: &DiamondNode,
) -> CostVal {
    match node {
        DiamondNode::Leaf { .. } => CostVal::Const(0),
        DiamondNode::Jump { block, next } => {
            let own = reductions[*block] as i64;
            match eval_diamond_cost(b, file, local_vals, reductions, next) {
                CostVal::Const(c) => CostVal::Const(own + c),
                CostVal::Dyn(v) => {
                    if own == 0 {
                        CostVal::Dyn(v)
                    } else {
                        CostVal::Dyn(b.ins().iadd_imm(v, own))
                    }
                }
            }
        }
        DiamondNode::Branch {
            block,
            cond,
            yes,
            no,
        } => {
            let own = reductions[*block] as i64;
            let cy = eval_diamond_cost(b, file, local_vals, reductions, yes);
            let cn = eval_diamond_cost(b, file, local_vals, reductions, no);
            match (cy, cn) {
                (CostVal::Const(y), CostVal::Const(n)) if y == n => CostVal::Const(own + y),
                (y, n) => {
                    let yv = match y {
                        CostVal::Const(c) => b.ins().iconst(types::I64, own + c),
                        CostVal::Dyn(v) => {
                            if own == 0 {
                                v
                            } else {
                                b.ins().iadd_imm(v, own)
                            }
                        }
                    };
                    let nv = match n {
                        CostVal::Const(c) => b.ins().iconst(types::I64, own + c),
                        CostVal::Dyn(v) => {
                            if own == 0 {
                                v
                            } else {
                                b.ins().iadd_imm(v, own)
                            }
                        }
                    };
                    let c = read_diamond_reg(b, file, local_vals, *cond);
                    CostVal::Dyn(b.ins().select(c, yv, nv))
                }
            }
        }
    }
}

fn eval_diamond_phi(
    b: &mut FunctionBuilder,
    file: RegisterFile<'_>,
    local_vals: &HashMap<Reg, V>,
    node: &DiamondNode,
    sources: &[(celc_mir::nested::Block, Reg)],
) -> Result<V, String> {
    match node {
        DiamondNode::Leaf { pred } => {
            let (_, reg) = sources
                .iter()
                .find(|(p, _)| p.0 == *pred)
                .ok_or("missing diamond Phi edge")?;
            Ok(read_diamond_reg(b, file, local_vals, *reg))
        }
        DiamondNode::Jump { next, .. } => eval_diamond_phi(b, file, local_vals, next, sources),
        DiamondNode::Branch { cond, yes, no, .. } => {
            let vy = eval_diamond_phi(b, file, local_vals, yes, sources)?;
            let vn = eval_diamond_phi(b, file, local_vals, no, sources)?;
            if vy == vn {
                return Ok(vy);
            }
            let c = read_diamond_reg(b, file, local_vals, *cond);
            Ok(b.ins().select(c, vy, vn))
        }
    }
}

pub(super) fn emit(
    b: &mut FunctionBuilder,
    batches: &BatchEmitter,
    labels: &[Block],
    validated: &[Option<Block>],
    prev: Variable,
    current: Variable,
    stable: V,
    bulk: V,
    present: &[V],
) -> Result<Vec<Block>, String> {
    let f = batches.f;
    let plans = batches.plans;
    let file = batches.file;
    let met = batches.meter;
    let mut precise = labels.to_vec();
    let Some(Region {
        header,
        active,
        order,
        bound,
        carries,
        used_slots,
        written_slots,
    }) = Region::plan(f, plans, file.indices, file.slots.len(), batches.reductions)
    else {
        return Ok(precise);
    };
    let mut preds = vec![0usize; f.blocks.len()];
    for blk in &f.blocks {
        if let Some(exit) = &blk.exit {
            for t in targets(exit) {
                preds[t] += 1;
            }
        }
    }
    let mut diamonds: Vec<Option<Diamond>> = (0..f.blocks.len()).map(|_| None).collect();
    let mut skipped = vec![false; f.blocks.len()];
    if !diamonds_disabled() {
    for &i in &order {
        if !active[i] || skipped[i] {
            continue;
        }
        if let Some(Exit::Branch { yes, no, .. }) = f.blocks[i].exit {
            if let Some((diamond, interior)) = plan_diamond(
                f,
                i,
                yes.0,
                no.0,
                &active,
                &header,
                plans,
                &preds,
                file,
                &skipped,
            ) {
                for b_id in interior {
                    skipped[b_id] = true;
                }
                diamonds[i] = Some(diamond);
            }
        }
    }
    }
    let hot: Vec<_> = plans
        .iter()
        .enumerate()
        .zip(&active)
        .map(|((i, plan), &enabled)| {
            (enabled && !skipped[i]).then(|| {
                let entry = b.create_block();
                let count = plan.as_ref().unwrap().phis;
                for op in &f.blocks[i].operations[..count] {
                    if is_scalar_phi(f, op) {
                        b.append_block_param(entry, types::I64);
                    }
                }
                entry
            })
        })
        .collect();
    let ingress = b.create_block();
    let slice_fuel = Variable::from_u32(5);
    b.declare_var(slice_fuel, types::I64);
    let mut used_mask = 0u64;
    for (idx, &used) in used_slots.iter().enumerate() {
        if used {
            used_mask |= 1u64 << idx;
        }
    }
    let written_indices: Vec<usize> = written_slots
        .iter()
        .enumerate()
        .filter_map(|(idx, &w)| (w && file.slots[idx].literal.is_none()).then_some(idx))
        .collect();
    for i in (0..plans.len()).filter(|&i| header[i]) {
        precise[i] = b.create_block();
        b.switch_to_block(labels[i]);
        let _ = bulk;
        let mut funded = stable;
        if used_mask != 0 {
            let regs_ready = available(b, present, 0, used_mask);
            funded = b.ins().band(funded, regs_ready);
        }
        if let Some(preds) = &plans[i].as_ref().unwrap().view_phi_preds {
            let p = b.use_var(prev);
            let mut pred_ok = b.ins().iconst(types::I8, 0);
            for &pred in preds {
                let matches = b.ins().icmp_imm(IntCC::Equal, p, pred as i64);
                pred_ok = b.ins().bor(pred_ok, matches);
            }
            funded = b.ins().band(funded, pred_ok);
        }
        let q = b.use_var(met.quantum);
        let q64 = b.ins().uextend(types::I64, q);
        let enough = b
            .ins()
            .icmp_imm(IntCC::UnsignedGreaterThanOrEqual, q64, bound[i]);
        let cancelled = b
            .ins()
            .atomic_load(types::I8, MemFlags::trusted(), batches.cancel);
        let failed = b
            .ins()
            .atomic_load(types::I8, MemFlags::trusted(), met.shared_failed);
        let interrupted = b.ins().bor(cancelled, failed);
        let ready = b.ins().band(funded, enough);
        let enter = b.ins().band_not(ready, interrupted);
        b.ins().brif(enter, ingress, &[], precise[i], &[]);
    }
    b.switch_to_block(ingress);
    let peak = b.ins().iconst(types::I32, 3);
    b.def_var(met.touched, peak);
    let q = b.use_var(met.quantum);
    let q64 = b.ins().uextend(types::I64, q);
    // Cap each funded run to at most 4,096 reductions so cancellation and shared-budget
    // failure are still observed promptly on large quanta without polling atomics on every
    // loop iteration.
    let cancel_stride = b.ins().iconst(types::I64, 4096);
    let granted = b.ins().umin(q64, cancel_stride);
    b.def_var(slice_fuel, granted);
    for (i, &slot) in file.slots.iter().enumerate() {
        if slot.literal.is_some() || !used_slots[i] {
            continue;
        }
        let v = RegisterFile::variable(i);
        b.declare_var(v, types::I64);
        let value = word(b, file.base, slot);
        b.def_var(v, value);
    }
    let phi_values =
        |b: &mut FunctionBuilder, i: usize, from: Option<usize>| -> Result<Vec<V>, String> {
            let count = plans[i].as_ref().unwrap().phis;
            f.blocks[i].operations[..count]
                .iter()
                .filter(|op| is_scalar_phi(f, op))
                .map(|op| {
                    let Op::Phi { sources, .. } = op else {
                        unreachable!()
                    };
                    if let Some(id) = from {
                        let (_, reg) = sources
                            .iter()
                            .find(|(pred, _)| pred.0 == id)
                            .ok_or("missing funded Phi edge")?;
                        return Ok(file.read(b, *reg, &Cache::Loop));
                    }
                    let ((_, first), rest) = sources.split_first().ok_or("empty funded Phi")?;
                    let pred = b.use_var(prev);
                    let mut v = file.read(b, *first, &Cache::Loop);
                    for (p, reg) in rest {
                        let value = file.read(b, *reg, &Cache::Loop);
                        let take = b.ins().icmp_imm(IntCC::Equal, pred, p.0 as i64);
                        v = b.ins().select(take, value, v);
                    }
                    Ok(v)
                })
                .collect()
        };
    let entries: Vec<_> = (0..plans.len())
        .filter(|&i| header[i])
        .map(|i| (i, b.create_block()))
        .collect();
    let mut dispatch = Switch::new();
    for &(i, entry) in &entries {
        dispatch.set_entry(i as u128, entry);
    }
    let block = b.use_var(current);
    dispatch.emit(b, block, entries[0].1);
    for (i, entry) in entries {
        b.switch_to_block(entry);
        let args = phi_values(b, i, None)?;
        b.ins().jump(hot[i].unwrap(), &args);
    }
    for (i, block) in f
        .blocks
        .iter()
        .enumerate()
        .filter(|(i, _)| active[*i] && !skipped[*i])
    {
        let label = hot[i].unwrap();
        b.switch_to_block(label);
        let phis = b.block_params(label).to_vec();
        let carried = carries[i];
        if header[i] {
            let sf = b.use_var(slice_fuel);
            let short = b.ins().icmp_imm(IntCC::UnsignedLessThan, sf, bound[i]);
            let run = b.create_block();
            let interrupted = b.create_block();
            // Entering a funded loop already proved all register variants are
            // valid (`stable == 1`), so side-exiting syncs the single counter
            // and jumps directly to `validated[i]`.
            let exit_target = validated[i].unwrap();
            b.ins().brif(short, interrupted, &[], run, &[]);
            b.switch_to_block(interrupted);
            b.set_cold_block(interrupted);
            let pos = b.ins().iconst(types::I32, i as i64);
            b.def_var(current, pos);
            file.flush_loop(b, &written_indices);
            carried.debit_single(b, slice_fuel);
            batch::sync_slice_fuel(b, met, slice_fuel, granted);
            b.ins().jump(exit_target, &[]);
            b.switch_to_block(run);
        }
        let phi_count = plans[i].as_ref().unwrap().phis;
        for (op, value) in block.operations[..phi_count]
            .iter()
            .filter(|op| is_scalar_phi(f, op))
            .zip(phis)
        {
            let Op::Phi { dest, .. } = op else {
                unreachable!()
            };
            file.write(b, *dest, value, &mut Cache::Loop);
        }
        let total = batches.emit(
            b,
            i,
            Cache::Loop,
            carried,
            Some((slice_fuel, granted, &written_indices, current)),
        )?;
        let edge = |b: &mut FunctionBuilder, j: usize| -> Result<_, String> {
            let allow_hot = hot[j].is_some()
                && plans[j]
                    .as_ref()
                    .and_then(|p| p.view_phi_preds.as_ref())
                    .is_none_or(|preds| preds.contains(&i));
            Ok(if allow_hot {
                (hot[j].unwrap(), phi_values(b, j, Some(i))?, true)
            } else {
                (labels[j], Vec::new(), false)
            })
        };
        match block.exit.as_ref().unwrap() {
            Exit::Jump(to) => {
                let (label, args, stays_hot) = edge(b, to.0)?;
                if header[to.0] || !stays_hot {
                    let pred = b.ins().iconst(types::I32, i as i64);
                    b.def_var(prev, pred);
                }
                let debit = if stays_hot {
                    total.sub(carries[to.0])
                } else {
                    total
                };
                debit.debit_single(b, slice_fuel);
                if !stays_hot {
                    let pos = b.ins().iconst(types::I32, to.0 as i64);
                    b.def_var(current, pos);
                    file.flush_loop(b, &written_indices);
                    batch::sync_slice_fuel(b, met, slice_fuel, granted);
                }
                b.ins().jump(label, &args);
            }
            Exit::Branch { condition, yes, no } => {
                if let Some(diamond) = &diamonds[i] {
                    let root_val = file.read(b, *condition, &Cache::Loop);
                    let root_cond = b.ins().icmp_imm(IntCC::NotEqual, root_val, 0);
                    let not_root = b.ins().bxor_imm(root_cond, 1);
                    let mut local_vals = HashMap::new();
                    let mut any_ov = None;
                    emit_diamond_node(b, f, file, met.done, &diamond.yes, root_cond, &mut local_vals, &mut any_ov)?;
                    emit_diamond_node(b, f, file, met.done, &diamond.no, not_root, &mut local_vals, &mut any_ov)?;
                    if let Some(bad) = any_ov {
                        let ok_blk = b.create_block();
                        let ov_blk = b.create_block();
                        let exit_yes = b.create_block();
                        let exit_no = b.create_block();
                        b.ins().brif(bad, ov_blk, &[], ok_blk, &[]);
                        b.switch_to_block(ov_blk);
                        b.set_cold_block(ov_blk);
                        let pred = b.ins().iconst(types::I32, i as i64);
                        b.def_var(prev, pred);
                        file.flush_loop(b, &written_indices);
                        total.debit_single(b, slice_fuel);
                        batch::sync_slice_fuel(b, met, slice_fuel, granted);
                        b.ins().brif(root_cond, exit_yes, &[], exit_no, &[]);
                        b.switch_to_block(exit_yes);
                        b.set_cold_block(exit_yes);
                        let py = b.ins().iconst(types::I32, yes.0 as i64);
                        b.def_var(current, py);
                        b.ins().jump(labels[yes.0], &[]);
                        b.switch_to_block(exit_no);
                        b.set_cold_block(exit_no);
                        let pn = b.ins().iconst(types::I32, no.0 as i64);
                        b.def_var(current, pn);
                        b.ins().jump(labels[no.0], &[]);
                        b.switch_to_block(ok_blk);
                    }
                    let cy = eval_diamond_cost(b, file, &local_vals, batches.reductions, &diamond.yes);
                    let cn = eval_diamond_cost(b, file, &local_vals, batches.reductions, &diamond.no);
                    let base_delta = total.cost - carries[diamond.join].cost;
                    match (cy, cn) {
                        (CostVal::Const(y), CostVal::Const(n)) if y == n => {
                            Charge {
                                cost: base_delta + y,
                            }
                            .debit_single(b, slice_fuel);
                        }
                        (y, n) => {
                            let yv = match y {
                                CostVal::Const(c) => b.ins().iconst(types::I64, base_delta + c),
                                CostVal::Dyn(v) => {
                                    if base_delta == 0 {
                                        v
                                    } else {
                                        b.ins().iadd_imm(v, base_delta)
                                    }
                                }
                            };
                            let nv = match n {
                                CostVal::Const(c) => b.ins().iconst(types::I64, base_delta + c),
                                CostVal::Dyn(v) => {
                                    if base_delta == 0 {
                                        v
                                    } else {
                                        b.ins().iadd_imm(v, base_delta)
                                    }
                                }
                            };
                            let debit = b.ins().select(root_val, yv, nv);
                            let sf = b.use_var(slice_fuel);
                            let left = b.ins().isub(sf, debit);
                            b.def_var(slice_fuel, left);
                        }
                    }
                    let join_phis = plans[diamond.join].as_ref().unwrap().phis;
                    let mut args = Vec::with_capacity(join_phis);
                    for op in &f.blocks[diamond.join].operations[..join_phis] {
                        if is_scalar_phi(f, op) {
                            let Op::Phi { sources, .. } = op else {
                                unreachable!()
                            };
                            let vy = eval_diamond_phi(b, file, &local_vals, &diamond.yes, sources)?;
                            let vn = eval_diamond_phi(b, file, &local_vals, &diamond.no, sources)?;
                            let v = if vy == vn {
                                vy
                            } else {
                                b.ins().select(root_val, vy, vn)
                            };
                            args.push(v);
                        }
                    }
                    b.ins().jump(hot[diamond.join].unwrap(), &args);
                    continue;
                }
                let test = file.read(b, *condition, &Cache::Loop);
                let mut fixups = Vec::new();
                let mut branch_edge = |b: &mut FunctionBuilder, j| -> Result<_, String> {
                    let (target, args, stays_hot) = edge(b, j)?;
                    let pending = if stays_hot {
                        total.sub(carries[j])
                    } else {
                        total
                    };
                    let needs_prev = header[j] || !stays_hot;
                    if stays_hot && !needs_prev && pending == Charge::default() {
                        return Ok((target, args));
                    }
                    let adjust = b.create_block();
                    fixups.push((adjust, j, pending, target, args, stays_hot, needs_prev));
                    Ok((adjust, Vec::new()))
                };
                let (y, ya) = branch_edge(b, yes.0)?;
                let (n, na) = branch_edge(b, no.0)?;
                b.ins().brif(test, y, &ya, n, &na);
                for (adjust, j, pending, target, args, stays_hot, needs_prev) in fixups {
                    b.switch_to_block(adjust);
                    if needs_prev {
                        let pred = b.ins().iconst(types::I32, i as i64);
                        b.def_var(prev, pred);
                    }
                    pending.debit_single(b, slice_fuel);
                    if !stays_hot {
                        let pos = b.ins().iconst(types::I32, j as i64);
                        b.def_var(current, pos);
                        file.flush_loop(b, &written_indices);
                        batch::sync_slice_fuel(b, met, slice_fuel, granted);
                    }
                    b.ins().jump(target, &args);
                }
            }
            _ => unreachable!(),
        }
    }
    Ok(precise)
}
