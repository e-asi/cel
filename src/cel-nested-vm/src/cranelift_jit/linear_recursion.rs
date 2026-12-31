//! Fold pure 1-parameter associative `u64 -> u64` linear recursion
//! (`if n == 0 { base } else { term(n) + f(n - 1) }`) into a 4x-unrolled
//! register accumulation loop when depth, memory, overflow, and fuel budgets
//! are statically & dynamically proven to complete within the active slice.

use std::collections::{HashMap, HashSet};

use celc_mir::{
    nested::{Binary, Exit, Function, Op, Reg, Unary},
    sum_layout::{Value as Literal, ValueShape},
};
use celc_parser::bitwise::Bitwise;
use cranelift_codegen::ir::{InstBuilder, MemFlags, Value, condcodes::IntCC, types};
use cranelift_frontend::FunctionBuilder;

use super::{
    OFF_MEMORY_LIMIT, OFF_MEMORY_PEAK, OFF_PEAK_DEPTH, OFF_SCALAR_NEXT_DEPTH,
    OFF_SCALAR_PEAK_BYTES, fuel_register::Counter,
};

#[derive(Clone)]
enum TermStep {
    Const { dest: Reg, val: u64 },
    Copy { dest: Reg, src: Reg },
    BitNot { dest: Reg, src: Reg },
    Add { dest: Reg, left: Reg, right: Reg },
    Sub { dest: Reg, left: Reg, right: Reg },
    Mul { dest: Reg, left: Reg, right: Reg, l_const: Option<u64>, r_const: Option<u64> },
    Div { dest: Reg, left: Reg, divisor: u64 },
    Rem { dest: Reg, left: Reg, divisor: u64 },
    BitAnd { dest: Reg, left: Reg, right: Reg },
    BitOr { dest: Reg, left: Reg, right: Reg },
    BitXor { dest: Reg, left: Reg, right: Reg },
    ShlImm { dest: Reg, left: Reg, shift: u64 },
    ShrImm { dest: Reg, left: Reg, shift: u64 },
}

pub(super) struct LinearRecursion {
    param: Reg,
    base_val: u64,
    cost0: u64,
    max_fast_n: u64,
    frame_bytes: u64,
    steps: Vec<TermStep>,
    term_reg: Reg,
}

impl LinearRecursion {
    pub(super) fn recognize(f: &Function, costs: &[u64], preds: &[usize]) -> Option<Self> {
        if f.signature.parameters.as_slice() != [ValueShape::U64]
            || f.signature.result != Some(ValueShape::U64)
            || !f.captures.is_empty()
            || f.recoverable
            || preds.first().copied() != Some(0)
            || costs.first().copied().unwrap_or(0) == 0
            || f.blocks.len() < 3
            || f.blocks.len() > 8
            || f.blocks.iter().any(|b| b.fault_target.is_some())
            || f.kinds
                .iter()
                .any(|s| !matches!(s, ValueShape::U64 | ValueShape::Bool))
        {
            return None;
        }
        let param = f.parameters[0];
        let b0 = &f.blocks[0];
        let Exit::Branch { condition, yes, no } = *b0.exit.as_ref()? else {
            return None;
        };
        let mut consts: HashMap<Reg, u64> = HashMap::new();
        let mut aliases: HashMap<Reg, Reg> = HashMap::new();
        let resolve = |r: Reg, map: &HashMap<Reg, Reg>| -> Reg {
            let mut cur = r;
            while let Some(&next) = map.get(&cur) {
                if next == cur {
                    break;
                }
                cur = next;
            }
            cur
        };

        let mut cond_is_zero: Option<bool> = None;
        for op in &b0.operations {
            match op {
                Op::Const {
                    dest,
                    value: Literal::U64(v),
                } => {
                    consts.insert(*dest, *v);
                }
                Op::Clone { dest, source } => {
                    aliases.insert(*dest, resolve(*source, &aliases));
                    if let Some(&c) = consts.get(source) {
                        consts.insert(*dest, c);
                    }
                }
                Op::Equal { dest, left, right } if *dest == condition => {
                    let l = resolve(*left, &aliases);
                    let r = resolve(*right, &aliases);
                    if (l == param && consts.get(&r) == Some(&0))
                        || (r == param && consts.get(&l) == Some(&0))
                    {
                        cond_is_zero = Some(true);
                    } else {
                        return None;
                    }
                }
                Op::Binary {
                    dest,
                    op: bop,
                    left,
                    right,
                } if *dest == condition => {
                    let l = resolve(*left, &aliases);
                    let r = resolve(*right, &aliases);
                    cond_is_zero = match bop {
                        Binary::Less if l == param && consts.get(&r) == Some(&1) => Some(true),
                        Binary::LessEqual if l == param && consts.get(&r) == Some(&0) => {
                            Some(true)
                        }
                        Binary::Greater if consts.get(&l) == Some(&1) && r == param => Some(true),
                        Binary::GreaterEqual if consts.get(&l) == Some(&0) && r == param => {
                            Some(true)
                        }
                        Binary::NotEqual
                            if (l == param && consts.get(&r) == Some(&0))
                                || (r == param && consts.get(&l) == Some(&0)) =>
                        {
                            Some(false)
                        }
                        Binary::Greater if l == param && consts.get(&r) == Some(&0) => {
                            Some(false)
                        }
                        Binary::GreaterEqual if l == param && consts.get(&r) == Some(&1) => {
                            Some(false)
                        }
                        Binary::Less if consts.get(&l) == Some(&0) && r == param => Some(false),
                        Binary::LessEqual if consts.get(&l) == Some(&1) && r == param => {
                            Some(false)
                        }
                        _ => return None,
                    };
                }
                _ => return None,
            }
        }
        let is_zero_yes = cond_is_zero?;
        let (base_blk, rec_start) = if is_zero_yes {
            (yes.0, no.0)
        } else {
            (no.0, yes.0)
        };
        if base_blk == rec_start
            || preds[base_blk] != 1
            || costs[base_blk] != 0
            || preds[rec_start] != 1
            || costs[rec_start] != 0
        {
            return None;
        }

        // Parse base block (returns constant or `n` when `n == 0`).
        let mut base_consts = consts.clone();
        let mut base_aliases = aliases.clone();
        for op in &f.blocks[base_blk].operations {
            match op {
                Op::Const {
                    dest,
                    value: Literal::U64(v),
                } => {
                    base_consts.insert(*dest, *v);
                }
                Op::Clone { dest, source } => {
                    base_aliases.insert(*dest, resolve(*source, &base_aliases));
                    if let Some(&c) = base_consts.get(source) {
                        base_consts.insert(*dest, c);
                    }
                }
                _ => return None,
            }
        }
        let Exit::Return(base_ret) = *f.blocks[base_blk].exit.as_ref()? else {
            return None;
        };
        let base_ret_r = resolve(base_ret, &base_aliases);
        let base_val = if base_ret_r == param {
            0
        } else {
            *base_consts.get(&base_ret)?
        };

        // Follow linear chain of single-predecessor zero-cost blocks for recursive arm.
        let mut rec_ops: Vec<&Op> = Vec::new();
        let mut cur = rec_start;
        let ret_reg = loop {
            if preds[cur] != 1 || costs[cur] != 0 {
                return None;
            }
            for op in &f.blocks[cur].operations {
                if matches!(op, Op::Phi { .. }) {
                    return None;
                }
                rec_ops.push(op);
            }
            match *f.blocks[cur].exit.as_ref()? {
                Exit::Jump(nxt) => {
                    if nxt.0 <= cur {
                        return None;
                    }
                    cur = nxt.0;
                }
                Exit::Return(r) => break r,
                _ => return None,
            }
        };

        // Derive tightest fast-path upper bound directly from the active slice budget:
        // runtime requires `(n + 1) * cost0 <= credit <= FUEL_SLICE`.
        let max_fast_n = (super::FUEL_SLICE as u64 / costs[0]).saturating_sub(1);
        if max_fast_n == 0 {
            return None;
        }
        // Static range analysis for `n in [0, max_fast_n]`.
        let (safe_ops, range_info) = super::branches::checked_u64_range_ops_with_args(
            f,
            Some(&[Some((0, max_fast_n))]),
            None,
            None,
        );

        let mut rec_consts = consts;
        let mut rec_aliases = aliases;
        let mut call_info: Option<(Reg, Reg)> = None;
        let mut def_map: HashMap<Reg, &Op> = HashMap::new();
        for &op in &rec_ops {
            match op {
                Op::Const {
                    dest,
                    value: Literal::U64(v),
                } => {
                    rec_consts.insert(*dest, *v);
                    def_map.insert(*dest, op);
                }
                Op::Clone { dest, source } => {
                    rec_aliases.insert(*dest, resolve(*source, &rec_aliases));
                    if let Some(&c) = rec_consts.get(source) {
                        rec_consts.insert(*dest, c);
                    }
                    def_map.insert(*dest, op);
                }
                Op::Call { dest, name, args } => {
                    if name != &f.name || args.len() != 1 || call_info.is_some() {
                        return None;
                    }
                    call_info = Some((*dest, args[0]));
                    def_map.insert(*dest, op);
                }
                Op::Unary { dest, .. } | Op::Binary { dest, .. } => {
                    def_map.insert(*dest, op);
                }
                _ => return None,
            }
        }
        let (call_dest, call_arg) = call_info?;
        // Verify `call_arg == param - 1`.
        let call_arg_r = resolve(call_arg, &rec_aliases);
        match def_map.get(&call_arg_r)? {
            Op::Binary {
                op: Binary::Subtract,
                left,
                right,
                ..
            } if resolve(*left, &rec_aliases) == param
                && rec_consts.get(&resolve(*right, &rec_aliases)) == Some(&1) => {}
            _ => return None,
        }

        // Verify `ret_reg == term_reg + call_dest` (or `call_dest + term_reg`).
        let ret_r = resolve(ret_reg, &rec_aliases);
        let term_reg = match def_map.get(&ret_r)? {
            Op::Binary {
                op: Binary::Add,
                left,
                right,
                ..
            } => {
                let l = resolve(*left, &rec_aliases);
                let r = resolve(*right, &rec_aliases);
                if l == call_dest {
                    *right
                } else if r == call_dest {
                    *left
                } else {
                    return None;
                }
            }
            _ => return None,
        };

        // Collect all registers needed to compute `term_reg`, verifying zero dependency on `call_dest`.
        let mut needed: HashSet<Reg> = HashSet::new();
        let mut stack = vec![term_reg];
        while let Some(r) = stack.pop() {
            if r == call_dest {
                return None;
            }
            if r == param || !needed.insert(r) {
                continue;
            }
            if rec_consts.contains_key(&r) {
                continue;
            }
            let op = *def_map.get(&r)?;
            for operand in celc_mir::nested::operand_iter(op) {
                stack.push(operand);
            }
        }

        // Refuse to fold if `rec_ops` contains any unconsumed non-pure operation
        // (e.g. dead checked arithmetic that could trap with FAULT_ARITHMETIC).
        for &op in &rec_ops {
            if matches!(op, Op::Const { .. } | Op::Clone { .. }) {
                continue;
            }
            let d = celc_mir::nested::defined_register_iter(op).next()?;
            if d != call_dest && d != call_arg_r && d != ret_r && !needed.contains(&d) {
                return None;
            }
        }

        // Build ordered TermStep sequence for `term_reg`.
        let mut steps: Vec<TermStep> = Vec::new();
        let mut emitted: HashSet<Reg> = HashSet::new();
        emitted.insert(param);
        for (&cr, &cv) in &rec_consts {
            if needed.contains(&cr) && !def_map.contains_key(&cr) {
                steps.push(TermStep::Const { dest: cr, val: cv });
                emitted.insert(cr);
            }
        }
        for &op in &rec_ops {
            let Some(d) = celc_mir::nested::defined_register_iter(op).next() else {
                continue;
            };
            if !needed.contains(&d) {
                continue;
            }
            let step = match op {
                Op::Const {
                    dest,
                    value: Literal::U64(v),
                } => TermStep::Const {
                    dest: *dest,
                    val: *v,
                },
                Op::Clone { dest, source } => {
                    if !emitted.contains(source) {
                        return None;
                    }
                    TermStep::Copy {
                        dest: *dest,
                        src: *source,
                    }
                }
                Op::Unary { dest, op: uop, value } => {
                    if !emitted.contains(value) || f.kinds[dest.0] != ValueShape::U64 {
                        return None;
                    }
                    match uop {
                        Unary::BitNot => TermStep::BitNot {
                            dest: *dest,
                            src: *value,
                        },
                        Unary::ToU64Bits => TermStep::Copy {
                            dest: *dest,
                            src: *value,
                        },
                        _ => return None,
                    }
                }
                Op::Binary {
                    dest,
                    op: bop,
                    left,
                    right,
                } => {
                    if !emitted.contains(left)
                        || !emitted.contains(right)
                        || f.kinds[dest.0] != ValueShape::U64
                    {
                        return None;
                    }
                    let lc = rec_consts.get(left).copied();
                    let rc = rec_consts.get(right).copied();
                    match bop {
                        Binary::Add => {
                            if !safe_ops.contains(dest) {
                                return None;
                            }
                            TermStep::Add {
                                dest: *dest,
                                left: *left,
                                right: *right,
                            }
                        }
                        Binary::Subtract => {
                            //Note: `checked_u64_range_ops_with_args` covers `[0, MAX_FAST_N]`;
                            // if `n - 1` were part of `term`, `n >= 1` in the loop, so check `safe_ops`
                            // OR `left == param && rc == Some(1)`.
                            if !safe_ops.contains(dest)
                                && !(resolve(*left, &rec_aliases) == param && rc == Some(1))
                            {
                                return None;
                            }
                            TermStep::Sub {
                                dest: *dest,
                                left: *left,
                                right: *right,
                            }
                        }
                        Binary::Multiply => {
                            if !safe_ops.contains(dest) {
                                return None;
                            }
                            TermStep::Mul {
                                dest: *dest,
                                left: *left,
                                right: *right,
                                l_const: lc,
                                r_const: rc,
                            }
                        }
                        Binary::Divide => {
                            let d_val = rc.filter(|&c| c > 0)?;
                            if !safe_ops.contains(dest) {
                                return None;
                            }
                            TermStep::Div {
                                dest: *dest,
                                left: *left,
                                divisor: d_val,
                            }
                        }
                        Binary::Remainder => {
                            let d_val = rc.filter(|&c| c > 0)?;
                            if !safe_ops.contains(dest) {
                                return None;
                            }
                            TermStep::Rem {
                                dest: *dest,
                                left: *left,
                                divisor: d_val,
                            }
                        }
                        Binary::Bits(Bitwise::And) => TermStep::BitAnd {
                            dest: *dest,
                            left: *left,
                            right: *right,
                        },
                        Binary::Bits(Bitwise::Or) => TermStep::BitOr {
                            dest: *dest,
                            left: *left,
                            right: *right,
                        },
                        Binary::Bits(Bitwise::Xor) => TermStep::BitXor {
                            dest: *dest,
                            left: *left,
                            right: *right,
                        },
                        Binary::Bits(Bitwise::Left) => {
                            let sh = rc.filter(|&c| c < 64)?;
                            if !safe_ops.contains(dest) {
                                return None;
                            }
                            TermStep::ShlImm {
                                dest: *dest,
                                left: *left,
                                shift: sh,
                            }
                        }
                        Binary::Bits(Bitwise::Right) => {
                            let sh = rc.filter(|&c| c < 64)?;
                            TermStep::ShrImm {
                                dest: *dest,
                                left: *left,
                                shift: sh,
                            }
                        }
                        _ => return None,
                    }
                }
                _ => return None,
            };
            steps.push(step);
            emitted.insert(d);
        }
        if !emitted.contains(&term_reg) {
            return None;
        }

        // Prove total accumulated sum `base_val + sum_{k=1..=max_fast_n} term(k) <= u64::MAX`.
        let (_, max_term) = range_info.regs.get(term_reg.0).copied().flatten()?;
        let max_sum = max_term.checked_mul(max_fast_n)?;
        let _ = base_val.checked_add(max_sum)?;

        Some(Self {
            param,
            base_val,
            cost0: costs[0],
            max_fast_n,
            frame_bytes: super::logical_frame_bytes(f) as u64,
            steps,
            term_reg,
        })
    }

    fn eval_term(&self, b: &mut FunctionBuilder, k_val: Value) -> Value {
        let mut vals: HashMap<Reg, Value> = HashMap::with_capacity(self.steps.len() + 1);
        vals.insert(self.param, k_val);
        for step in &self.steps {
            let v = match *step {
                TermStep::Const { val, .. } => b.ins().iconst(types::I64, val as i64),
                TermStep::Copy { src, .. } => vals[&src],
                TermStep::BitNot { src, .. } => b.ins().bnot(vals[&src]),
                TermStep::Add { left, right, .. } => b.ins().iadd(vals[&left], vals[&right]),
                TermStep::Sub { left, right, .. } => b.ins().isub(vals[&left], vals[&right]),
                TermStep::Mul {
                    left,
                    right,
                    l_const,
                    r_const,
                    ..
                } => super::lower::emit_fast_unchecked_mul(
                    b,
                    vals[&left],
                    vals[&right],
                    l_const,
                    r_const,
                ),
                TermStep::Div { left, divisor, .. } => super::ops::lower_unchecked_u64_div_rem(
                    b,
                    Binary::Divide,
                    vals[&left],
                    vals[&left],
                    Some(divisor),
                ),
                TermStep::Rem { left, divisor, .. } => super::ops::lower_unchecked_u64_div_rem(
                    b,
                    Binary::Remainder,
                    vals[&left],
                    vals[&left],
                    Some(divisor),
                ),
                TermStep::BitAnd { left, right, .. } => b.ins().band(vals[&left], vals[&right]),
                TermStep::BitOr { left, right, .. } => b.ins().bor(vals[&left], vals[&right]),
                TermStep::BitXor { left, right, .. } => b.ins().bxor(vals[&left], vals[&right]),
                TermStep::ShlImm { left, shift, .. } => {
                    b.ins().ishl_imm(vals[&left], shift as i64)
                }
                TermStep::ShrImm { left, shift, .. } => {
                    b.ins().ushr_imm(vals[&left], shift as i64)
                }
            };
            let dest = match *step {
                TermStep::Const { dest, .. }
                | TermStep::Copy { dest, .. }
                | TermStep::BitNot { dest, .. }
                | TermStep::Add { dest, .. }
                | TermStep::Sub { dest, .. }
                | TermStep::Mul { dest, .. }
                | TermStep::Div { dest, .. }
                | TermStep::Rem { dest, .. }
                | TermStep::BitAnd { dest, .. }
                | TermStep::BitOr { dest, .. }
                | TermStep::BitXor { dest, .. }
                | TermStep::ShlImm { dest, .. }
                | TermStep::ShrImm { dest, .. } => dest,
            };
            vals.insert(dest, v);
        }
        vals[&self.term_reg]
    }

    pub(super) fn emit(
        &self,
        b: &mut FunctionBuilder,
        ctx: Value,
        n_val: Value,
        next_rem: Value,
        fuel: Counter,
    ) {
        let ptr_ty = b.func.dfg.value_type(ctx);
        let check_mem_blk = b.create_block();
        let alloc_depth_blk = b.create_block();
        let commit_depth_blk = b.create_block();
        let run_loop_blk = b.create_block();
        let loop4_hdr = b.create_block();
        let loop4_body = b.create_block();
        let tail_hdr = b.create_block();
        let tail_body = b.create_block();
        let done_blk = b.create_block();
        let normal_blk = b.create_block();

        for _ in 0..5 {
            b.append_block_param(loop4_hdr, types::I64);
        }
        b.append_block_param(tail_hdr, types::I64);
        b.append_block_param(tail_hdr, types::I64);

        // 1. Check `1 <= n <= max_fast_n`, `next_rem >= n`, and `credit >= (n + 1) * cost0`.
        let nm1 = b.ins().iadd_imm(n_val, -1);
        let in_range = b
            .ins()
            .icmp_imm(IntCC::UnsignedLessThan, nm1, self.max_fast_n as i64);
        let has_depth = b
            .ins()
            .icmp(IntCC::UnsignedGreaterThanOrEqual, next_rem, n_val);
        let np1 = b.ins().iadd_imm(n_val, 1);
        let total_cost = if self.cost0 == 1 {
            np1
        } else {
            b.ins().imul_imm(np1, self.cost0 as i64)
        };
        let credit = fuel.get(b);
        let funded = b
            .ins()
            .icmp(IntCC::SignedGreaterThanOrEqual, credit, total_cost);
        let ok1 = b.ins().band(in_range, has_depth);
        let ok = b.ins().band(ok1, funded);
        b.ins().brif(ok, check_mem_blk, &[], normal_blk, &[]);

        // 2. Check / account for new peak scalar recursion depth & frame memory.
        b.switch_to_block(check_mem_blk);
        let deepest_rem = b.ins().isub(next_rem, n_val);
        let floor = b
            .ins()
            .load(types::I64, MemFlags::trusted(), ctx, OFF_SCALAR_NEXT_DEPTH);
        let needs_new_depth = b
            .ins()
            .icmp(IntCC::UnsignedLessThan, deepest_rem, floor);
        b.ins()
            .brif(needs_new_depth, alloc_depth_blk, &[], run_loop_blk, &[]);

        b.switch_to_block(alloc_depth_blk);
        let admitted_floor = b.ins().umin(next_rem, floor);
        let new_levels = b.ins().isub(admitted_floor, deepest_rem);
        let added_bytes = if self.frame_bytes == 0 {
            b.ins().iconst(ptr_ty, 0)
        } else {
            let raw = b.ins().imul_imm(new_levels, self.frame_bytes as i64);
            if ptr_ty == types::I64 {
                raw
            } else {
                b.ins().ireduce(ptr_ty, raw)
            }
        };
        let parent_bytes = b
            .ins()
            .load(ptr_ty, MemFlags::trusted(), ctx, OFF_SCALAR_PEAK_BYTES);
        let limit = b
            .ins()
            .load(ptr_ty, MemFlags::trusted(), ctx, OFF_MEMORY_LIMIT);
        let avail = b.ins().isub(limit, parent_bytes);
        let fits_mem = b
            .ins()
            .icmp(IntCC::UnsignedLessThanOrEqual, added_bytes, avail);
        b.ins()
            .brif(fits_mem, commit_depth_blk, &[], normal_blk, &[]);

        b.switch_to_block(commit_depth_blk);
        let min_d = b
            .ins()
            .load(types::I64, MemFlags::trusted(), ctx, OFF_PEAK_DEPTH);
        let min_d2 = b.ins().umin(min_d, deepest_rem);
        b.ins()
            .store(MemFlags::trusted(), min_d2, ctx, OFF_PEAK_DEPTH);
        let new_total = b.ins().iadd(parent_bytes, added_bytes);
        b.ins()
            .store(MemFlags::trusted(), new_total, ctx, OFF_SCALAR_PEAK_BYTES);
        b.ins()
            .store(MemFlags::trusted(), deepest_rem, ctx, OFF_SCALAR_NEXT_DEPTH);
        let mem_peak = b
            .ins()
            .load(ptr_ty, MemFlags::trusted(), ctx, OFF_MEMORY_PEAK);
        let mem_peak2 = b.ins().umax(mem_peak, new_total);
        b.ins()
            .store(MemFlags::trusted(), mem_peak2, ctx, OFF_MEMORY_PEAK);
        b.ins().jump(run_loop_blk, &[]);

        // 3. Debit exact `(n + 1) * cost0` fuel and run 4x-unrolled register loop `k = 1..=n`.
        b.switch_to_block(run_loop_blk);
        let left = b.ins().isub(credit, total_cost);
        fuel.set(b, left);
        fuel.write_abi(b, ctx);
        let k1 = b.ins().iconst(types::I64, 1);
        let a0 = b.ins().iconst(types::I64, self.base_val as i64);
        let z = b.ins().iconst(types::I64, 0);
        b.ins().jump(loop4_hdr, &[k1, a0, z, z, z]);

        b.switch_to_block(loop4_hdr);
        let lp = b.block_params(loop4_hdr).to_vec();
        let k_cur = lp[0];
        let k_end4 = b.ins().iadd_imm(k_cur, 3);
        let has4 = b
            .ins()
            .icmp(IntCC::UnsignedLessThanOrEqual, k_end4, n_val);
        let s01 = b.ins().iadd(lp[1], lp[2]);
        let s23 = b.ins().iadd(lp[3], lp[4]);
        let merged_acc = b.ins().iadd(s01, s23);
        b.ins()
            .brif(has4, loop4_body, &[], tail_hdr, &[k_cur, merged_acc]);

        b.switch_to_block(loop4_body);
        let k_p1 = b.ins().iadd_imm(k_cur, 1);
        let k_p2 = b.ins().iadd_imm(k_cur, 2);
        let t0 = self.eval_term(b, k_cur);
        let t1 = self.eval_term(b, k_p1);
        let t2 = self.eval_term(b, k_p2);
        let t3 = self.eval_term(b, k_end4);
        let na0 = b.ins().iadd(lp[1], t0);
        let na1 = b.ins().iadd(lp[2], t1);
        let na2 = b.ins().iadd(lp[3], t2);
        let na3 = b.ins().iadd(lp[4], t3);
        let k_next4 = b.ins().iadd_imm(k_cur, 4);
        b.ins().jump(loop4_hdr, &[k_next4, na0, na1, na2, na3]);

        b.switch_to_block(tail_hdr);
        let tp = b.block_params(tail_hdr).to_vec();
        let tk = tp[0];
        let tacc = tp[1];
        let more = b.ins().icmp(IntCC::UnsignedLessThanOrEqual, tk, n_val);
        b.ins().brif(more, tail_body, &[], done_blk, &[]);

        b.switch_to_block(tail_body);
        let tt = self.eval_term(b, tk);
        let tacc_next = b.ins().iadd(tacc, tt);
        let tk_next = b.ins().iadd_imm(tk, 1);
        b.ins().jump(tail_hdr, &[tk_next, tacc_next]);

        b.switch_to_block(done_blk);
        let ok_status = b.ins().iconst(types::I8, 0);
        b.ins().return_(&[ok_status, tacc]);

        b.switch_to_block(normal_blk);
    }
}
