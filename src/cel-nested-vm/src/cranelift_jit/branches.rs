#![allow(clippy::type_complexity)]

use std::collections::HashSet;

use super::ops::trap_if;
use super::FAULT_ARITHMETIC;
use cranelift_codegen::ir::{types, Block, InstBuilder, Value as ClifVal};
use cranelift_frontend::FunctionBuilder;
use celc_mir::nested::{defined_register_iter, Binary, Block as MirBlock, Exit, Function, Op, Reg};
use celc_mir::sum_layout::{Value, ValueShape};

/// With lo < hi on the only incoming edge, hi - lo fits and so does
/// lo + (hi - lo) / 2. The midpoint is below hi, so its increment fits too.
pub(super) fn checked_midpoint_ops(f: &Function, predecessors: &[usize]) -> HashSet<Reg> {
    let mut safe = HashSet::new();
    let has_div = f.blocks.iter().flat_map(|block| &block.operations).any(|op|
        matches!(op, Op::Binary { op: Binary::Divide, .. }));
    let has_sub = f.blocks.iter().flat_map(|block| &block.operations).any(|op|
        matches!(op, Op::Binary { op: Binary::Subtract, .. }));
    if !has_div && !has_sub {
        return safe;
    }
    let mut definitions = vec![None; f.kinds.len()];
    let mut midpoints = HashSet::new();
    for (block, body) in f.blocks.iter().enumerate() {
        for op in &body.operations {
            for register in defined_register_iter(op) {
                definitions[register.0] = Some((block, op));
            }
        }
    }
    for block in &f.blocks {
        let Some(Exit::Branch { condition, yes, .. }) = block.exit else { continue; };
        if yes.0 == 0 || predecessors[yes.0] != 1 {
            continue;
        }
        // Also prove `x - 1` cannot underflow on the true edge of `x > 0` (or `0 < x`).
        if let Some((_, Op::Binary { op: cmp_op, left: cl, right: cr, .. })) = definitions[condition.0] {
            let nonzero = match cmp_op {
                Binary::Greater if f.kinds[cl.0] == ValueShape::U64
                    && matches!(definitions[cr.0], Some((_, Op::Const { value: Value::U64(0), .. }))) => Some(*cl),
                Binary::Less if f.kinds[cr.0] == ValueShape::U64
                    && matches!(definitions[cl.0], Some((_, Op::Const { value: Value::U64(0), .. }))) => Some(*cr),
                _ => None,
            };
            if let Some(x) = nonzero {
                for op in &f.blocks[yes.0].operations {
                    if let Op::Binary { dest, op: Binary::Subtract, left, right } = op {
                        if *left == x && matches!(definitions[right.0], Some((_, Op::Const { value: Value::U64(1), .. }))) {
                            safe.insert(*dest);
                        }
                    }
                }
            }
        }
        if !has_div { continue; }
        let Some((_, Op::Binary { op: Binary::Less, left: lo, right: hi, .. })) =
            definitions[condition.0] else { continue; };
        if f.kinds[lo.0] != ValueShape::U64 {
            continue;
        }
        for op in &f.blocks[yes.0].operations {
            let Op::Binary { dest, op: Binary::Add, left, right } = op else { continue; };
            if left != lo {
                continue;
            }
            let Some((div_block, Op::Binary { op: Binary::Divide, left: span, right: divisor, .. })) =
                definitions[right.0] else { continue; };
            if div_block != yes.0 || !matches!(definitions[divisor.0],
                Some((_, Op::Const { value: Value::U64(2), .. })))
            {
                continue;
            }
            let Some((sub_block, Op::Binary { op: Binary::Subtract, left: upper, right: lower, .. })) =
                definitions[span.0] else { continue; };
            if sub_block == yes.0 && upper == hi && lower == lo {
                safe.insert(*span);
                safe.insert(*dest);
                midpoints.insert(*dest);
            }
        }
    }
    if !midpoints.is_empty() {
        for block in &f.blocks {
            for op in &block.operations {
                if let Op::Binary { dest, op: Binary::Add, left, right } = op {
                    if midpoints.contains(left) && matches!(definitions[right.0],
                        Some((_, Op::Const { value: Value::U64(1), .. })))
                    {
                        safe.insert(*dest);
                    }
                }
            }
        }
    }
    safe
}

/// When a single-predecessor block `yes` is entered only on `lo < hi` (or `hi > lo`)
/// for `i64`/`u64`, throughout the region dominated by `yes`:
/// - `lo <= MAX - 1`, so `lo + 1` cannot overflow;
/// - `hi >= MIN + 1`, so `hi - 1` cannot underflow.
pub(super) fn checked_induction_ops(f: &Function, predecessors: &[usize]) -> HashSet<Reg> {
    let mut safe = HashSet::new();
    let has_add_or_sub = f.blocks.iter().flat_map(|block| &block.operations).any(|op| {
        matches!(op, Op::Binary { op: Binary::Add | Binary::Subtract, .. })
    });
    if !has_add_or_sub {
        return safe;
    }
    let mut definitions = vec![None; f.kinds.len()];
    for (block, body) in f.blocks.iter().enumerate() {
        for op in &body.operations {
            for register in defined_register_iter(op) {
                definitions[register.0] = Some((block, op));
            }
        }
    }
    let mut preds: Vec<Vec<usize>> = vec![Vec::new(); f.blocks.len()];
    for (bi, blk) in f.blocks.iter().enumerate() {
        match blk.exit {
            Some(Exit::Jump(t)) => preds[t.0].push(bi),
            Some(Exit::Branch { yes: y, no: n, .. }) => {
                preds[y.0].push(bi);
                preds[n.0].push(bi);
            }
            _ => {}
        }
    }
    for block in &f.blocks {
        let Some(Exit::Branch { condition, yes, .. }) = block.exit else { continue; };
        if yes.0 == 0 || predecessors[yes.0] != 1 {
            continue;
        }
        let (lo_reg, hi_reg) = match definitions[condition.0] {
            Some((_, Op::Binary { op: Binary::Less, left, right, .. })) => (*left, *right),
            Some((_, Op::Binary { op: Binary::Greater, left, right, .. })) => (*right, *left),
            _ => continue,
        };
        if !matches!(f.kinds[lo_reg.0], ValueShape::I64 | ValueShape::U64)
            || f.kinds[lo_reg.0] != f.kinds[hi_reg.0]
        {
            continue;
        }
        let is_one = |r: Reg| matches!(
            (&f.kinds[lo_reg.0], definitions[r.0]),
            (ValueShape::I64, Some((_, Op::Const { value: Value::I64(1), .. })))
                | (ValueShape::U64, Some((_, Op::Const { value: Value::U64(1), .. })))
        );
        let mut dom = vec![false; f.blocks.len()];
        dom[yes.0] = true;
        loop {
            let mut changed = false;
            for bi in 0..f.blocks.len() {
                if dom[bi] || preds[bi].is_empty() { continue; }
                if preds[bi].iter().all(|&p| dom[p]) {
                    dom[bi] = true;
                    changed = true;
                }
            }
            if !changed { break; }
        }
        for (bi, &in_dom) in dom.iter().enumerate() {
            if !in_dom { continue; }
            for op in &f.blocks[bi].operations {
                match op {
                    Op::Binary { dest, op: Binary::Add, left, right } => {
                        if (*left == lo_reg && is_one(*right)) || (*right == lo_reg && is_one(*left)) {
                            safe.insert(*dest);
                        }
                    }
                    Op::Binary { dest, op: Binary::Subtract, left, right }
                        if *left == hi_reg && is_one(*right) => {
                            safe.insert(*dest);
                        }
                    _ => {}
                }
            }
        }
    }
    safe
}

/// Sound `[min, max]` interval analysis for `u64` registers.
/// Proves `Add`, `Subtract`, `Multiply` cannot overflow/underflow,
/// `ShiftLeft`/`ShiftRight` shift amount is `< 64`, and non-constant
/// `Divide`/`Remainder` cannot divide by zero.
#[derive(Clone)]
pub(super) struct U64RangeInfo {
    pub regs: Vec<Option<(u64, u64)>>,
    pub record_fields: std::collections::HashMap<(Reg, usize), (u64, u64)>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SumPayloadRange {
    Unset,
    Empty,
    Range(u64, u64),
    Unknown,
}

impl SumPayloadRange {
    #[inline]
    fn join(self, other: Self) -> Self {
        match (self, other) {
            (Self::Unknown, _) | (_, Self::Unknown) => Self::Unknown,
            (Self::Unset, x) | (x, Self::Unset) => x,
            (Self::Empty, x) | (x, Self::Empty) => x,
            (Self::Range(a0, a1), Self::Range(b0, b1)) => Self::Range(a0.min(b0), a1.max(b1)),
        }
    }
}

fn is_u64_sum_shape(shape: &ValueShape) -> bool {
    matches!(shape, ValueShape::Result(_, _) | ValueShape::Option(_))
}

fn scalar_leaf_return_range(f: &Function) -> Option<(u64, u64)> {
    let [blk] = f.blocks.as_slice() else { return None };
    let Some(Exit::Return(ret)) = blk.exit else { return None };
    if f.kinds.get(ret.0) != Some(&ValueShape::U64) {
        return None;
    }
    if blk.operations.iter().any(|op| matches!(op, Op::Call { .. } | Op::CallUnit { .. })) {
        return None;
    }
    let (_, info) = checked_u64_range_ops_with_args(f, None, None, None);
    info.regs.get(ret.0).copied().flatten()
}

fn sum_leaf_return_range(f: &Function) -> Option<(u64, u64)> {
    if f.blocks.is_empty() || f.blocks.len() > 8 {
        return None;
    }
    if !f.signature.result.as_ref().is_some_and(is_u64_sum_shape) {
        return None;
    }
    for (bi, blk) in f.blocks.iter().enumerate() {
        if blk.operations.iter().any(|op| matches!(op, Op::Call { .. } | Op::CallUnit { .. })) {
            return None;
        }
        match blk.exit {
            Some(Exit::Jump(t)) if t.0 > bi => {}
            Some(Exit::Branch { yes, no, .. }) if yes.0 > bi && no.0 > bi => {}
            Some(Exit::Return(_)) => {}
            _ => return None,
        }
    }
    let (_, _, sum_ranges) = checked_u64_range_ops_inner(f, None, None, None);
    let mut joined = SumPayloadRange::Unset;
    let mut saw_ret = false;
    for blk in &f.blocks {
        if let Some(Exit::Return(ret)) = blk.exit {
            saw_ret = true;
            let sr = sum_ranges.get(ret.0).copied().unwrap_or(SumPayloadRange::Unknown);
            if sr == SumPayloadRange::Unset || sr == SumPayloadRange::Unknown {
                return None;
            }
            joined = joined.join(sr);
        }
    }
    if !saw_ret {
        return None;
    }
    match joined {
        SumPayloadRange::Range(lo, hi) => Some((lo, hi)),
        _ => None,
    }
}

pub(super) fn checked_u64_range_ops(
    f: &Function,
    functions: &std::collections::HashMap<&str, &Function>,
) -> (HashSet<Reg>, U64RangeInfo) {
    checked_u64_range_ops_with_args(f, None, None, Some(functions))
}

pub(super) fn checked_u64_range_ops_with_args(
    f: &Function,
    param_ranges: Option<&[Option<(u64, u64)>]>,
    param_field_ranges: Option<&std::collections::HashMap<(usize, usize), (u64, u64)>>,
    functions: Option<&std::collections::HashMap<&str, &Function>>,
) -> (HashSet<Reg>, U64RangeInfo) {
    let (safe, info, _) = checked_u64_range_ops_inner(f, param_ranges, param_field_ranges, functions);
    (safe, info)
}

fn find_pure_local_u64_vecs(f: &Function) -> Vec<Option<usize>> {
    let n = f.kinds.len();
    let mut alias_root: Vec<Option<usize>> = vec![None; n];
    let mut roots: Vec<usize> = Vec::new();
    for blk in &f.blocks {
        for op in &blk.operations {
            if let Op::VecNew { dest, .. } = op {
                if matches!(&f.kinds[dest.0], ValueShape::Vector(elem) if **elem == ValueShape::U64) {
                    alias_root[dest.0] = Some(dest.0);
                    roots.push(dest.0);
                }
            }
        }
    }
    if roots.is_empty() {
        return alias_root;
    }
    let mut invalid: HashSet<usize> = HashSet::new();
    let mut changed = true;
    while changed {
        changed = false;
        for blk in &f.blocks {
            for op in &blk.operations {
                match op {
                    Op::VecPush { dest, source, .. } => {
                        if let Some(r) = alias_root[source.0] {
                            if alias_root[dest.0] != Some(r) {
                                alias_root[dest.0] = Some(r);
                                changed = true;
                            }
                        }
                    }
                    Op::Clone { dest, source } => {
                        if let Some(r) = alias_root[source.0] {
                            if alias_root[dest.0] != Some(r) {
                                alias_root[dest.0] = Some(r);
                                changed = true;
                            }
                        }
                    }
                    Op::Phi { dest, sources } => {
                        let mut found: Option<usize> = None;
                        let mut all_same = !sources.is_empty();
                        for &(_, s) in sources {
                            match (found, alias_root[s.0]) {
                                (None, Some(r)) => found = Some(r),
                                (Some(r0), Some(r1)) if r0 == r1 => {}
                                _ => { all_same = false; }
                            }
                        }
                        if let Some(r) = found {
                            if all_same {
                                if alias_root[dest.0] != Some(r) {
                                    alias_root[dest.0] = Some(r);
                                    changed = true;
                                }
                            } else {
                                invalid.insert(r);
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    for blk in &f.blocks {
        for op in &blk.operations {
            match op {
                Op::VecNew { .. }
                | Op::VecPush { .. }
                | Op::Clone { .. }
                | Op::Phi { .. }
                | Op::Len { .. }
                | Op::Index { .. } => {}
                _ => {
                    for r in celc_mir::nested::operand_iter(op) {
                        if let Some(root) = alias_root[r.0] {
                            invalid.insert(root);
                        }
                    }
                }
            }
        }
        match &blk.exit {
            Some(Exit::Return(r)) => {
                if let Some(root) = alias_root[r.0] { invalid.insert(root); }
            }
            Some(Exit::ReturnCaptured { reply, values }) => {
                for r in reply.iter().chain(values.iter()) {
                    if let Some(root) = alias_root[r.0] { invalid.insert(root); }
                }
            }
            _ => {}
        }
    }
    if !invalid.is_empty() {
        for slot in &mut alias_root {
            if let Some(r) = *slot {
                if invalid.contains(&r) {
                    *slot = None;
                }
            }
        }
    }
    alias_root
}

fn checked_u64_range_ops_inner(
    f: &Function,
    param_ranges: Option<&[Option<(u64, u64)>]>,
    param_field_ranges: Option<&std::collections::HashMap<(usize, usize), (u64, u64)>>,
    functions: Option<&std::collections::HashMap<&str, &Function>>,
) -> (HashSet<Reg>, U64RangeInfo, Vec<SumPayloadRange>) {
    use celc_parser::bitwise::Bitwise;

    let mut safe = HashSet::new();
    let n = f.kinds.len();
    let has_interest = f.blocks.iter().flat_map(|b| &b.operations).any(|op| {
        matches!(
            op,
            Op::Binary {
                dest,
                op: Binary::Add
                    | Binary::Subtract
                    | Binary::Multiply
                    | Binary::Divide
                    | Binary::Remainder
                    | Binary::Bits(Bitwise::Left | Bitwise::Right),
                ..
            } if f.kinds[dest.0] == ValueShape::U64
        ) || matches!(op, Op::Call { .. } | Op::Make { .. })
    });
    if !has_interest {
        return (
            safe,
            U64RangeInfo { regs: vec![None; n], record_fields: std::collections::HashMap::new() },
            vec![SumPayloadRange::Unknown; n],
        );
    }

    #[inline]
    fn bit_union_max(a: u64, b: u64) -> u64 {
        let m = a | b;
        if m == 0 {
            0
        } else {
            u64::MAX >> m.leading_zeros()
        }
    }

    let vec_alias_root = find_pure_local_u64_vecs(f);
    let mut vec_elem_ranges: std::collections::HashMap<usize, (u64, u64)> = std::collections::HashMap::new();
    let mut record_fields: std::collections::HashMap<(Reg, usize), (u64, u64)> = std::collections::HashMap::new();
    let mut sum_ranges: Vec<SumPayloadRange> = vec![SumPayloadRange::Unknown; n];

    let mut ranges: Vec<Option<(u64, u64)>> = vec![None; n];
    let mut phi_updates: Vec<u8> = vec![0; n];

    if let Some(pfr) = param_field_ranges {
        for (&(param_idx, field_idx), &rng) in pfr {
            if let Some(&param_reg) = f.parameters.get(param_idx) {
                record_fields.insert((param_reg, field_idx), rng);
            }
        }
    }

    let mut handled_sum = vec![false; n];
    for blk in &f.blocks {
        for op in &blk.operations {
            match op {
                Op::Make { dest, .. } | Op::Clone { dest, .. } | Op::Phi { dest, .. }
                    if is_u64_sum_shape(&f.kinds[dest.0]) =>
                {
                    handled_sum[dest.0] = true;
                    sum_ranges[dest.0] = SumPayloadRange::Unset;
                }
                Op::Call { dest, name, .. } if is_u64_sum_shape(&f.kinds[dest.0]) => {
                    if let Some((lo, hi)) = functions
                        .and_then(|fns| fns.get(name.as_str()).copied())
                        .and_then(sum_leaf_return_range)
                    {
                        handled_sum[dest.0] = true;
                        sum_ranges[dest.0] = SumPayloadRange::Range(lo, hi);
                    }
                }
                _ => {}
            }
        }
    }

    // Parameters and any non-handled defining ops start at full u64 range
    // (or caller-provided bounds when analyzing an inlined leaf).
    let mut handled_def = vec![false; n];
    for blk in &f.blocks {
        for op in &blk.operations {
            match op {
                Op::Const { dest, value: Value::U64(_) }
                | Op::Clone { dest, .. }
                | Op::Phi { dest, .. }
                | Op::Binary { dest, .. }
                | Op::Len { dest, .. }
                    if f.kinds[dest.0] == ValueShape::U64 =>
                {
                    handled_def[dest.0] = true;
                }
                Op::Field { dest, .. } if f.kinds[dest.0] == ValueShape::U64 => {
                    handled_def[dest.0] = true;
                }
                Op::Extract { dest, source, .. }
                    if f.kinds[dest.0] == ValueShape::U64 && handled_sum[source.0] =>
                {
                    handled_def[dest.0] = true;
                }
                Op::Index { dest, source, .. }
                    if f.kinds[dest.0] == ValueShape::U64
                        && (f.kinds[source.0] == ValueShape::Binary || vec_alias_root[source.0].is_some()) =>
                {
                    handled_def[dest.0] = true;
                }
                Op::Call { dest, name, .. } if f.kinds[dest.0] == ValueShape::U64 => {
                    if let Some(r) = functions
                        .and_then(|fns| fns.get(name.as_str()).copied())
                        .and_then(scalar_leaf_return_range)
                    {
                        handled_def[dest.0] = true;
                        ranges[dest.0] = Some(r);
                    } else {
                        ranges[dest.0] = Some((0, u64::MAX));
                    }
                }
                _ => {
                    for r in defined_register_iter(op) {
                        if f.kinds[r.0] == ValueShape::U64 {
                            ranges[r.0] = Some((0, u64::MAX));
                        }
                    }
                }
            }
        }
    }
    for (r, shape) in f.kinds.iter().enumerate() {
        if *shape == ValueShape::U64 && !handled_def[r] {
            ranges[r] = Some((0, u64::MAX));
        }
    }
    if let Some(pr) = param_ranges {
        for (i, &param) in f.parameters.iter().enumerate() {
            if f.kinds[param.0] == ValueShape::U64 {
                if let Some(r) = pr.get(i).copied().flatten() {
                    ranges[param.0] = Some(r);
                }
            }
        }
    }

    let mut converged = false;
    for _iter in 0..16 {
        let mut changed = false;
        for blk in &f.blocks {
            for op in &blk.operations {
                match op {
                    Op::Const { dest, value: Value::U64(v) }
                        if f.kinds[dest.0] == ValueShape::U64 =>
                    {
                        let next = Some((*v, *v));
                        if ranges[dest.0] != next {
                            ranges[dest.0] = next;
                            changed = true;
                        }
                    }
                    Op::VecPush { source, value, .. } => {
                        if let (Some(root), Some((v_lo, v_hi))) = (vec_alias_root[source.0], ranges[value.0]) {
                            let next = match vec_elem_ranges.get(&root).copied() {
                                None => (v_lo, v_hi),
                                Some((o_lo, o_hi)) => (o_lo.min(v_lo), o_hi.max(v_hi)),
                            };
                            if vec_elem_ranges.get(&root).copied() != Some(next) {
                                vec_elem_ranges.insert(root, next);
                                changed = true;
                            }
                        }
                    }
                    Op::Record { dest, fields } => {
                        for (fi, &f_reg) in fields.iter().enumerate() {
                            if f.kinds[f_reg.0] == ValueShape::U64 {
                                if let Some(r) = ranges[f_reg.0] {
                                    if record_fields.get(&(*dest, fi)).copied() != Some(r) {
                                        record_fields.insert((*dest, fi), r);
                                        changed = true;
                                    }
                                }
                            }
                        }
                    }
                    Op::Field { dest, source, index } if f.kinds[dest.0] == ValueShape::U64 => {
                        let next = record_fields.get(&(*source, *index)).copied().or(Some((0, u64::MAX)));
                        if ranges[dest.0] != next {
                            ranges[dest.0] = next;
                            changed = true;
                        }
                    }
                    Op::Make { dest, payload, .. } if handled_sum[dest.0] => {
                        let next = match payload {
                            None => SumPayloadRange::Empty,
                            Some(p) if f.kinds[p.0] == ValueShape::U64 => match ranges[p.0] {
                                Some((lo, hi)) => SumPayloadRange::Range(lo, hi),
                                None => SumPayloadRange::Unset,
                            },
                            Some(_) => SumPayloadRange::Unknown,
                        };
                        if sum_ranges[dest.0] != next {
                            sum_ranges[dest.0] = next;
                            changed = true;
                        }
                    }
                    Op::Extract { dest, source, .. }
                        if f.kinds[dest.0] == ValueShape::U64 && handled_sum[source.0] =>
                    {
                        let next = match sum_ranges[source.0] {
                            SumPayloadRange::Range(lo, hi) => Some((lo, hi)),
                            SumPayloadRange::Unknown => Some((0, u64::MAX)),
                            SumPayloadRange::Unset | SumPayloadRange::Empty => None,
                        };
                        if ranges[dest.0] != next {
                            ranges[dest.0] = next;
                            changed = true;
                        }
                    }
                    Op::Index { dest, source, .. }
                        if f.kinds[dest.0] == ValueShape::U64
                            && f.kinds[source.0] == ValueShape::Binary =>
                    {
                        let next = Some((0, 255));
                        if ranges[dest.0] != next {
                            ranges[dest.0] = next;
                            changed = true;
                        }
                    }
                    Op::Index { dest, source, .. }
                        if f.kinds[dest.0] == ValueShape::U64
                            && vec_alias_root[source.0].is_some() =>
                    {
                        let root = vec_alias_root[source.0].unwrap();
                        let next = vec_elem_ranges.get(&root).copied();
                        if ranges[dest.0] != next {
                            ranges[dest.0] = next;
                            changed = true;
                        }
                    }
                    Op::Len { dest, .. } if f.kinds[dest.0] == ValueShape::U64 => {
                        let next = Some((0, 1u64 << 48));
                        if ranges[dest.0] != next {
                            ranges[dest.0] = next;
                            changed = true;
                        }
                    }
                    Op::Clone { dest, source } => {
                        if f.kinds[dest.0] == ValueShape::U64 && f.kinds[source.0] == ValueShape::U64 {
                            let next = ranges[source.0];
                            if ranges[dest.0] != next {
                                ranges[dest.0] = next;
                                changed = true;
                            }
                        } else if handled_sum[dest.0] {
                            let next = sum_ranges[source.0];
                            if sum_ranges[dest.0] != next {
                                sum_ranges[dest.0] = next;
                                changed = true;
                            }
                        } else if let ValueShape::Struct { fields, .. } = &f.kinds[dest.0] {
                            for fi in 0..fields.len() {
                                if let Some(&r) = record_fields.get(&(*source, fi)) {
                                    if record_fields.get(&(*dest, fi)).copied() != Some(r) {
                                        record_fields.insert((*dest, fi), r);
                                        changed = true;
                                    }
                                }
                            }
                        }
                    }
                    Op::Phi { dest, sources } if handled_sum[dest.0] => {
                        let mut joined = SumPayloadRange::Unset;
                        for &(_, src) in sources {
                            joined = joined.join(sum_ranges[src.0]);
                        }
                        if sum_ranges[dest.0] != joined {
                            sum_ranges[dest.0] = joined;
                            changed = true;
                        }
                    }
                    Op::Phi { dest, sources } if f.kinds[dest.0] == ValueShape::U64 => {
                        let mut joined: Option<(u64, u64)> = None;
                        for &(_, src) in sources {
                            if let Some((lo, hi)) = ranges[src.0] {
                                joined = Some(match joined {
                                    None => (lo, hi),
                                    Some((jlo, jhi)) => (jlo.min(lo), jhi.max(hi)),
                                });
                            }
                        }
                        if let Some((mut lo, mut hi)) = joined {
                            if let Some((old_lo, old_hi)) = ranges[dest.0] {
                                if lo < old_lo || hi > old_hi {
                                    if phi_updates[dest.0] >= 2 {
                                        lo = 0;
                                        hi = u64::MAX;
                                    } else {
                                        phi_updates[dest.0] += 1;
                                    }
                                }
                            } else {
                                phi_updates[dest.0] = 1;
                            }
                            let next = Some((lo, hi));
                            if ranges[dest.0] != next {
                                ranges[dest.0] = next;
                                changed = true;
                            }
                        }
                    }
                    Op::Binary { dest, op: bin_op, left, right }
                        if f.kinds[dest.0] == ValueShape::U64 =>
                    {
                        let next = if f.kinds[left.0] == ValueShape::U64
                            && f.kinds[right.0] == ValueShape::U64
                        {
                            match (ranges[left.0], ranges[right.0]) {
                                (Some((l_lo, l_hi)), Some((r_lo, r_hi))) => {
                                    let r = match bin_op {
                                        Binary::Bits(Bitwise::And) => (0, l_hi.min(r_hi)),
                                        Binary::Bits(Bitwise::Or) => {
                                            (l_lo.max(r_lo), bit_union_max(l_hi, r_hi))
                                        }
                                        Binary::Bits(Bitwise::Xor) => (0, bit_union_max(l_hi, r_hi)),
                                        Binary::Bits(Bitwise::Right) => {
                                            if r_hi < 64 {
                                                (l_lo >> r_hi, l_hi >> r_lo)
                                            } else {
                                                (0, l_hi)
                                            }
                                        }
                                        Binary::Bits(Bitwise::Left) => {
                                            if r_hi < 64 && l_hi <= (u64::MAX >> r_hi) {
                                                (l_lo << r_lo, l_hi << r_hi)
                                            } else {
                                                (0, u64::MAX)
                                            }
                                        }
                                        Binary::Add => {
                                            (l_lo.saturating_add(r_lo), l_hi.saturating_add(r_hi))
                                        }
                                        Binary::Subtract => {
                                            (l_lo.saturating_sub(r_hi), l_hi.saturating_sub(r_lo))
                                        }
                                        Binary::Multiply => {
                                            (l_lo.saturating_mul(r_lo), l_hi.saturating_mul(r_hi))
                                        }
                                        Binary::Divide => {
                                            if let (Some(q_lo), Some(q_hi)) = (l_lo.checked_div(r_hi), l_hi.checked_div(r_lo)) {
                                                (q_lo, q_hi)
                                            } else if let Some(q_lo) = l_lo.checked_div(r_hi) {
                                                (q_lo, l_hi)
                                            } else {
                                                (0, 0)
                                            }
                                        }
                                        Binary::Remainder => {
                                            if r_hi > 0 {
                                                (0, l_hi.min(r_hi - 1))
                                            } else {
                                                (0, 0)
                                            }
                                        }
                                        _ => (0, u64::MAX),
                                    };
                                    Some(r)
                                }
                                _ => None,
                            }
                        } else {
                            Some((0, u64::MAX))
                        };
                        if ranges[dest.0] != next {
                            ranges[dest.0] = next;
                            changed = true;
                        }
                    }
                    _ => {}
                }
            }
        }
        if !changed {
            converged = true;
            break;
        }
    }
    if !converged {
        return (
            safe,
            U64RangeInfo { regs: vec![None; n], record_fields: std::collections::HashMap::new() },
            vec![SumPayloadRange::Unknown; n],
        );
    }

    for blk in &f.blocks {
        for op in &blk.operations {
            let Op::Binary { dest, op: bin_op, left, right } = op else { continue; };
            if f.kinds[dest.0] != ValueShape::U64
                || f.kinds[left.0] != ValueShape::U64
                || f.kinds[right.0] != ValueShape::U64
            {
                continue;
            }
            let (Some((l_lo, l_hi)), Some((r_lo, r_hi))) = (ranges[left.0], ranges[right.0]) else {
                continue;
            };
            let is_safe = match bin_op {
                Binary::Add => l_hi.checked_add(r_hi).is_some(),
                Binary::Subtract => l_lo >= r_hi,
                Binary::Multiply => l_hi.checked_mul(r_hi).is_some(),
                Binary::Divide | Binary::Remainder => r_lo > 0 && r_lo != r_hi,
                Binary::Bits(Bitwise::Left | Bitwise::Right) => r_hi < 64,
                _ => false,
            };
            if is_safe {
                safe.insert(*dest);
            }
        }
    }
    (safe, U64RangeInfo { regs: ranges, record_fields }, sum_ranges)
}

// If-convert a pair of scalar Phi updates where just one arm increments
// a bound. Speculative overflow is a fault only when that arm was taken.
pub(super) fn select_increment(
    f: &Function,
    yes: MirBlock,
    no: MirBlock,
    predecessors: &[usize],
    safepoints: &[bool],
    block_phis: &[Vec<(Reg, Vec<(MirBlock, Reg)>)>],
    safe_ops: &HashSet<Reg>,
    builder: &mut FunctionBuilder,
    cond: ClifVal,
    regs: &mut [Vec<ClifVal>],
    fault: Block,
) -> Option<(MirBlock, Vec<ClifVal>)> {
    if yes == no
        || predecessors[yes.0] != 1
        || predecessors[no.0] != 1
        || safepoints[yes.0]
        || safepoints[no.0]
    {
        return None;
    }
    let left = &f.blocks[yes.0];
    let right = &f.blocks[no.0];
    let Some(Exit::Jump(join)) = left.exit else {
        return None;
    };
    if right.exit != left.exit || join == yes || join == no {
        return None;
    }
    let (ops, on_true) = if left.operations.is_empty() {
        (&right.operations, false)
    } else if right.operations.is_empty() {
        (&left.operations, true)
    } else {
        return None;
    };
    let [Op::Const {
        dest: one,
        value: Value::U64(1),
    }, Op::Binary {
        dest,
        op: Binary::Add,
        left: value,
        right: rhs,
    }] = ops.as_slice()
    else {
        return None;
    };
    if rhs != one || value == one || f.kinds[dest.0] != ValueShape::U64 {
        return None;
    }
    let phis = &block_phis[join.0];
    if phis.len() < 2 {
        return None;
    }
    let one_val = builder.ins().iconst(types::I64, 1);
    let next = if safe_ops.contains(dest) {
        builder.ins().iadd(regs[value.0][0], one_val)
    } else {
        let (next, overflow) = builder.ins().uadd_overflow(regs[value.0][0], one_val);
        let taken = if on_true {
            cond
        } else {
            builder
                .ins()
                .icmp_imm(cranelift_codegen::ir::condcodes::IntCC::Equal, cond, 0)
        };
        let bad = builder.ins().band(taken, overflow);
        trap_if(builder, bad, fault, FAULT_ARITHMETIC);
        next
    };
    regs[one.0] = vec![one_val];
    regs[dest.0] = vec![next];
    let mut args = Vec::new();
    for (_, sources) in phis {
        let source = |block| sources.iter().find(|(b, _)| *b == block).unwrap().1;
        for (&a, &b) in regs[source(yes).0].iter().zip(&regs[source(no).0]) {
            args.push(if a == b {
                a
            } else {
                builder.ins().select(cond, a, b)
            });
        }
    }
    Some((join, args))
}


/// If-convert a small, pure/guarded scalar diamond or branch chain (e.g. `case`
/// literals, `if` chains, guarded comparisons) into branchless `select` (`cmov`).
pub(super) fn select_diamond(
    f: &Function,
    root_idx: usize,
    yes: MirBlock,
    no: MirBlock,
    predecessors: &[usize],
    safepoints: &[bool],
    costs: &[u64],
    block_phis: &[Vec<(Reg, Vec<(MirBlock, Reg)>)>],
    copies: &std::collections::HashMap<(usize, usize), HashSet<Reg>>,
    threaded_targets: &[bool],
    is_split_loop: &dyn Fn(usize) -> bool,
    safe_ops: &HashSet<Reg>,
    const_ints: &mut [Option<u64>],
    builder: &mut FunctionBuilder,
    root_cond: ClifVal,
    regs: &mut [Vec<ClifVal>],
    fault: Block,
) -> Option<(MirBlock, Vec<ClifVal>, Vec<usize>, Option<ClifVal>)> {
    use celc_mir::nested::Unary;
    use celc_parser::bitwise::Bitwise;
    use cranelift_codegen::ir::condcodes::{FloatCC, IntCC};

    if yes == no {
        return None;
    }

    let find_join = |start: MirBlock| -> Option<MirBlock> {
        let mut cur = start;
        for _ in 0..16 {
            if predecessors[cur.0] != 1 && !block_phis[cur.0].is_empty() {
                return Some(cur);
            }
            match f.blocks[cur.0].exit.as_ref()? {
                Exit::Jump(next) => cur = *next,
                Exit::Branch { yes: y, .. } => cur = *y,
                _ => return None,
            }
        }
        None
    };

    let join = find_join(yes).or_else(|| find_join(no))?;
    if join.0 == root_idx || block_phis[join.0].is_empty() {
        return None;
    }

    // H6a: Do not if-convert a single-sided floating-point comparison diamond
    // (`if va >= 8.0 { va = va - 8.0 }`) that updates a `Float` Phi at `join`.
    // Rare FP wrap/reset branches predict near-100% in hardware, whereas eager
    // `fsub/fadd + select` injects +6 cycles onto every iteration's critical FP
    // recurrence chain. Integer counter Phis (`if x > 2.0 { hits += 1 }`) remain
    // eligible because integer `uextend + iadd` is off the FP recurrence chain.
    if (yes == join || no == join)
        && block_phis[join.0]
            .iter()
            .any(|(d, _)| matches!(f.kinds[d.0], ValueShape::Float(_)))
    {
        if let Some(Exit::Branch { condition, .. }) = f.blocks[root_idx].exit {
            let is_float_cond = f.blocks[root_idx].operations.iter().any(|op| match op {
                Op::Equal { dest, left, .. }
                | Op::Binary { dest, left, .. }
                    if *dest == condition =>
                {
                    matches!(f.kinds[left.0], ValueShape::Float(_))
                }
                _ => false,
            });
            if is_float_cond {
                return None;
            }
        }
    }

    enum RegionNode {
        Leaf { pred_block: MirBlock, cost: u64 },
        Jump { block: usize, next: Box<RegionNode> },
        Branch { block: usize, cond_reg: Reg, yes: Box<RegionNode>, no: Box<RegionNode> },
        SubDiamond {
            block: usize,
            cond_reg: Reg,
            yes: Box<RegionNode>,
            no: Box<RegionNode>,
            sub_join: usize,
            cont: Box<RegionNode>,
        },
    }

    let is_scalar_int = |s: &ValueShape| matches!(s, ValueShape::I64 | ValueShape::U64);
    let is_scalar_cmp = |s: &ValueShape| {
        matches!(s, ValueShape::I64 | ValueShape::U64 | ValueShape::Bool | ValueShape::Narrow(_) | ValueShape::Float(_))
    };

    let op_admissible = |op: &Op, local_consts: &std::collections::HashMap<Reg, u64>| -> bool {
        match op {
            Op::Const { dest, value } => {
                (matches!(f.kinds[dest.0], ValueShape::I64 | ValueShape::U64 | ValueShape::Bool)
                    && matches!(value, Value::I64(_) | Value::U64(_) | Value::Bool(_)))
                    || (matches!(f.kinds[dest.0], ValueShape::Float(_))
                        && matches!(value, Value::Float(_)))
            }
            Op::Clone { source, .. } => is_scalar_cmp(&f.kinds[source.0]),
            Op::Equal { left, .. } => is_scalar_cmp(&f.kinds[left.0]),
            Op::Unary { op: u_op, value, .. } => {
                let s = &f.kinds[value.0];
                match u_op {
                    Unary::Not => matches!(s, ValueShape::Bool),
                    Unary::BitNot | Unary::ToU64Bits => is_scalar_int(s),
                    Unary::Neg => matches!(s, ValueShape::Float(_)),
                    _ => false,
                }
            }
            Op::Binary { op: b_op, left, right, .. } => {
                let s = &f.kinds[left.0];
                if is_scalar_int(s) {
                    match b_op {
                        Binary::Bits(Bitwise::And | Bitwise::Or | Bitwise::Xor)
                        | Binary::NotEqual
                        | Binary::Less
                        | Binary::LessEqual
                        | Binary::Greater
                        | Binary::GreaterEqual => true,
                        Binary::Bits(Bitwise::Left | Bitwise::Right) => {
                            let shift = const_ints[right.0].or_else(|| local_consts.get(right).copied());
                            shift.is_some_and(|v| v < 64)
                        }
                        Binary::Add | Binary::Subtract | Binary::Multiply => true,
                        Binary::Divide | Binary::Remainder if *s == ValueShape::U64 => {
                            const_ints[right.0]
                                .or_else(|| local_consts.get(right).copied())
                                .is_some_and(|v| v > 0)
                        }
                        _ => false,
                    }
                } else if matches!(s, ValueShape::Float(_)) {
                    matches!(
                        b_op,
                        Binary::Add
                            | Binary::Subtract
                            | Binary::Multiply
                            | Binary::Divide
                            | Binary::NotEqual
                            | Binary::Less
                            | Binary::LessEqual
                            | Binary::Greater
                            | Binary::GreaterEqual
                    )
                } else {
                    false
                }
            }
            _ => false,
        }
    };

    let mut interior: Vec<usize> = Vec::new();
    let mut seen: HashSet<usize> = HashSet::new();
    let mut local_consts: std::collections::HashMap<Reg, u64> = std::collections::HashMap::new();
    let mut leaf_preds: Vec<MirBlock> = Vec::new();
    let mut shared_leaf_visits: std::collections::HashMap<usize, usize> = std::collections::HashMap::new();

    #[allow(clippy::too_many_arguments)]
    fn build_node(
        f: &Function,
        join: MirBlock,
        allow_shared_leaves: bool,
        parent_blk: usize,
        target: MirBlock,
        predecessors: &[usize],
        safepoints: &[bool],
        costs: &[u64],
        block_phis: &[Vec<(Reg, Vec<(MirBlock, Reg)>)>],
        copies: &std::collections::HashMap<(usize, usize), HashSet<Reg>>,
        threaded_targets: &[bool],
        is_split_loop: &dyn Fn(usize) -> bool,
        interior: &mut Vec<usize>,
        seen: &mut HashSet<usize>,
        local_consts: &mut std::collections::HashMap<Reg, u64>,
        leaf_preds: &mut Vec<MirBlock>,
        shared_leaf_visits: &mut std::collections::HashMap<usize, usize>,
        op_admissible: &dyn Fn(&Op, &std::collections::HashMap<Reg, u64>) -> bool,
        is_scalar_cmp: &dyn Fn(&ValueShape) -> bool,
    ) -> Option<RegionNode> {
        if target == join {
            if copies.contains_key(&(parent_blk, join.0)) {
                return None;
            }
            leaf_preds.push(MirBlock(parent_blk));
            return Some(RegionNode::Leaf { pred_block: MirBlock(parent_blk), cost: 0 });
        }
        let b = target.0;
        if allow_shared_leaves
            && predecessors[b] >= 2
            && !safepoints[b]
            && block_phis[b].is_empty()
            && !copies.contains_key(&(parent_blk, b))
            && !copies.contains_key(&(b, join.0))
            && !threaded_targets[b]
            && !is_split_loop(b)
            && matches!(f.blocks[b].exit, Some(Exit::Jump(next)) if next == join)
            && f.blocks[b].operations.len() <= 8
            && f.blocks[b].operations.iter().all(|op| matches!(
                op,
                Op::Const { dest, value }
                    if (matches!(f.kinds[dest.0], ValueShape::I64 | ValueShape::U64 | ValueShape::Bool)
                        && matches!(value, Value::I64(_) | Value::U64(_) | Value::Bool(_)))
                        || (matches!(f.kinds[dest.0], ValueShape::Float(_))
                            && matches!(value, Value::Float(_)))
            ))
        {
            *shared_leaf_visits.entry(b).or_insert(0) += 1;
            if seen.insert(b) {
                if interior.len() >= 16 {
                    return None;
                }
                for op in &f.blocks[b].operations {
                    if let Op::Const { dest, value } = op {
                        match value {
                            Value::I64(v) => { local_consts.insert(*dest, *v as u64); }
                            Value::U64(v) => { local_consts.insert(*dest, *v); }
                            Value::Bool(v) => { local_consts.insert(*dest, u64::from(*v)); }
                            _ => {}
                        }
                    }
                }
                interior.push(b);
                leaf_preds.push(MirBlock(b));
                return Some(RegionNode::Jump {
                    block: b,
                    next: Box::new(RegionNode::Leaf { pred_block: MirBlock(b), cost: 0 }),
                });
            }
            return Some(RegionNode::Leaf { pred_block: MirBlock(b), cost: costs[b] });
        }
        if interior.len() >= 16
            || !seen.insert(b)
            || predecessors[b] != 1
            || safepoints[b]
            || !block_phis[b].is_empty()
            || copies.contains_key(&(parent_blk, b))
            || threaded_targets[b]
            || is_split_loop(b)
        {
            return None;
        }
        let blk = &f.blocks[b];
        if blk.operations.len() > 16 {
            return None;
        }
        for op in &blk.operations {
            if !op_admissible(op, local_consts) {
                return None;
            }
            if let Op::Const { dest, value } = op {
                match value {
                    Value::I64(v) => { local_consts.insert(*dest, *v as u64); }
                    Value::U64(v) => { local_consts.insert(*dest, *v); }
                    Value::Bool(v) => { local_consts.insert(*dest, u64::from(*v)); }
                    _ => {}
                }
            }
        }
        interior.push(b);
        match blk.exit.as_ref()? {
            Exit::Jump(next) => {
                let child = build_node(
                    f, join, allow_shared_leaves, b, *next, predecessors, safepoints, costs, block_phis, copies, threaded_targets,
                    is_split_loop, interior, seen, local_consts, leaf_preds, shared_leaf_visits, op_admissible, is_scalar_cmp,
                )?;
                Some(RegionNode::Jump { block: b, next: Box::new(child) })
            }
            Exit::Branch { condition, yes, no } => {
                // Check if this branch converges at a private interior sub-join (e.g. nested if/else-if chain).
                let find_sub = |start: MirBlock| -> Option<MirBlock> {
                    let mut cur = start;
                    for _ in 0..16 {
                        if cur == join {
                            return None;
                        }
                        if predecessors[cur.0] != 1 {
                            return Some(cur);
                        }
                        match f.blocks[cur.0].exit.as_ref()? {
                            Exit::Jump(next) => cur = *next,
                            Exit::Branch { yes: y, .. } => cur = *y,
                            _ => return None,
                        }
                    }
                    None
                };
                if let Some(sub_join) = find_sub(*yes).or_else(|| find_sub(*no)) {
                    let sj = sub_join.0;
                    if interior.len() < 16
                        && !seen.contains(&sj)
                        && predecessors[sj] >= 2
                        && !safepoints[sj]
                        && !threaded_targets[sj]
                        && !is_split_loop(sj)
                        && !block_phis[sj].is_empty()
                    {
                        let mut sub_leaves = Vec::new();
                        let y = build_node(
                            f, sub_join, false, b, *yes, predecessors, safepoints, costs, block_phis, copies, threaded_targets,
                            is_split_loop, interior, seen, local_consts, &mut sub_leaves, shared_leaf_visits, op_admissible, is_scalar_cmp,
                        )?;
                        let n = build_node(
                            f, sub_join, false, b, *no, predecessors, safepoints, costs, block_phis, copies, threaded_targets,
                            is_split_loop, interior, seen, local_consts, &mut sub_leaves, shared_leaf_visits, op_admissible, is_scalar_cmp,
                        )?;
                        if sub_leaves.len() != predecessors[sj] || !seen.insert(sj) {
                            return None;
                        }
                        let sj_blk = &f.blocks[sj];
                        if sj_blk.operations.len() > 16 {
                            return None;
                        }
                        for op in &sj_blk.operations {
                            if let Op::Phi { dest, sources } = op {
                                if !is_scalar_cmp(&f.kinds[dest.0]) {
                                    return None;
                                }
                                for &pred in &sub_leaves {
                                    if !sources.iter().any(|(pb, _)| *pb == pred) {
                                        return None;
                                    }
                                }
                            } else {
                                if !op_admissible(op, local_consts) {
                                    return None;
                                }
                                if let Op::Const { dest, value } = op {
                                    match value {
                                        Value::I64(v) => { local_consts.insert(*dest, *v as u64); }
                                        Value::U64(v) => { local_consts.insert(*dest, *v); }
                                        Value::Bool(v) => { local_consts.insert(*dest, u64::from(*v)); }
                                        _ => {}
                                    }
                                }
                            }
                        }
                        interior.push(sj);
                        let cont = match sj_blk.exit.as_ref()? {
                            Exit::Jump(next) => build_node(
                                f, join, allow_shared_leaves, sj, *next, predecessors, safepoints, costs, block_phis, copies, threaded_targets,
                                is_split_loop, interior, seen, local_consts, leaf_preds, shared_leaf_visits, op_admissible, is_scalar_cmp,
                            )?,
                            _ => return None,
                        };
                        return Some(RegionNode::SubDiamond {
                            block: b,
                            cond_reg: *condition,
                            yes: Box::new(y),
                            no: Box::new(n),
                            sub_join: sj,
                            cont: Box::new(cont),
                        });
                    }
                }
                let y = build_node(
                    f, join, allow_shared_leaves, b, *yes, predecessors, safepoints, costs, block_phis, copies, threaded_targets,
                    is_split_loop, interior, seen, local_consts, leaf_preds, shared_leaf_visits, op_admissible, is_scalar_cmp,
                )?;
                let n = build_node(
                    f, join, allow_shared_leaves, b, *no, predecessors, safepoints, costs, block_phis, copies, threaded_targets,
                    is_split_loop, interior, seen, local_consts, leaf_preds, shared_leaf_visits, op_admissible, is_scalar_cmp,
                )?;
                Some(RegionNode::Branch { block: b, cond_reg: *condition, yes: Box::new(y), no: Box::new(n) })
            }
            _ => None,
        }
    }

    let yes_node = build_node(
        f, join, true, root_idx, yes, predecessors, safepoints, costs, block_phis, copies, threaded_targets,
        is_split_loop, &mut interior, &mut seen, &mut local_consts, &mut leaf_preds, &mut shared_leaf_visits, &op_admissible, &is_scalar_cmp,
    )?;
    let no_node = build_node(
        f, join, true, root_idx, no, predecessors, safepoints, costs, block_phis, copies, threaded_targets,
        is_split_loop, &mut interior, &mut seen, &mut local_consts, &mut leaf_preds, &mut shared_leaf_visits, &op_admissible, &is_scalar_cmp,
    )?;

    if interior.is_empty() {
        return None;
    }
    for (&b, &visits) in &shared_leaf_visits {
        if visits != predecessors[b] {
            return None;
        }
    }

    for (dest, sources) in &block_phis[join.0] {
        if !is_scalar_cmp(&f.kinds[dest.0]) {
            return None;
        }
        for &pred in &leaf_preds {
            if !sources.iter().any(|(b, _)| *b == pred) {
                return None;
            }
        }
    }

    fn emit_block_ops(
        f: &Function,
        b: usize,
        taken: ClifVal,
        safe_ops: &HashSet<Reg>,
        const_ints: &mut [Option<u64>],
        const_i64: &mut std::collections::HashMap<ClifVal, u64>,
        builder: &mut FunctionBuilder,
        regs: &mut [Vec<ClifVal>],
        any_ov: &mut Option<ClifVal>,
    ) {
        for op in &f.blocks[b].operations {
            if matches!(op, Op::Phi { .. }) {
                continue;
            }
            match op {
                Op::Const { dest, value } => {
                    let v = match value {
                        Value::I64(x) => {
                            const_ints[dest.0] = Some(*x as u64);
                            let v = builder.ins().iconst(types::I64, *x);
                            const_i64.insert(v, *x as u64);
                            v
                        }
                        Value::U64(x) => {
                            const_ints[dest.0] = Some(*x);
                            let v = builder.ins().iconst(types::I64, *x as i64);
                            const_i64.insert(v, *x);
                            v
                        }
                        Value::Bool(x) => {
                            let c = u64::from(*x);
                            const_ints[dest.0] = Some(c);
                            let v = builder.ins().iconst(types::I8, i64::from(*x));
                            const_i64.insert(v, c);
                            v
                        }
                        Value::Float(celc_mir::sum_layout::FloatValue::F64(bits)) => {
                            builder.ins().f64const(f64::from_bits(*bits))
                        }
                        Value::Float(celc_mir::sum_layout::FloatValue::F32(bits)) => {
                            builder.ins().f32const(f32::from_bits(*bits))
                        }
                        _ => unreachable!(),
                    };
                    regs[dest.0] = vec![v];
                }
                Op::Clone { dest, source } => {
                    regs[dest.0] = regs[source.0].clone();
                    const_ints[dest.0] = const_ints[source.0];
                }
                Op::Equal { dest, left, right } => {
                    let a = regs[left.0][0];
                    let b = regs[right.0][0];
                    let eq = if matches!(f.kinds[left.0], ValueShape::Float(_)) {
                        builder.ins().fcmp(FloatCC::Equal, a, b)
                    } else {
                        builder.ins().icmp(IntCC::Equal, a, b)
                    };
                    regs[dest.0] = vec![eq];
                }
                Op::Unary { dest, op: u_op, value } => {
                    let v = regs[value.0][0];
                    let out = match u_op {
                        Unary::Not => builder.ins().bxor_imm(v, 1),
                        Unary::BitNot => builder.ins().bnot(v),
                        Unary::ToU64Bits => v,
                        Unary::Neg => builder.ins().fneg(v),
                        _ => unreachable!(),
                    };
                    regs[dest.0] = vec![out];
                }
                Op::Binary { dest, op: b_op, left, right } => {
                    let a = regs[left.0][0];
                    let b_val = regs[right.0][0];
                    let s = &f.kinds[left.0];
                    let out = if matches!(s, ValueShape::Float(_)) {
                        match b_op {
                            Binary::Add => builder.ins().fadd(a, b_val),
                            Binary::Subtract => builder.ins().fsub(a, b_val),
                            Binary::Multiply => builder.ins().fmul(a, b_val),
                            Binary::Divide => builder.ins().fdiv(a, b_val),
                            Binary::NotEqual => builder.ins().fcmp(FloatCC::NotEqual, a, b_val),
                            Binary::Less => builder.ins().fcmp(FloatCC::LessThan, a, b_val),
                            Binary::LessEqual => builder.ins().fcmp(FloatCC::LessThanOrEqual, a, b_val),
                            Binary::Greater => builder.ins().fcmp(FloatCC::GreaterThan, a, b_val),
                            Binary::GreaterEqual => builder.ins().fcmp(FloatCC::GreaterThanOrEqual, a, b_val),
                            _ => unreachable!(),
                        }
                    } else {
                        let signed = *s == ValueShape::I64;
                        match b_op {
                            Binary::Bits(Bitwise::And) => builder.ins().band(a, b_val),
                            Binary::Bits(Bitwise::Or) => builder.ins().bor(a, b_val),
                            Binary::Bits(Bitwise::Xor) => builder.ins().bxor(a, b_val),
                            Binary::Bits(Bitwise::Left) => builder.ins().ishl(a, b_val),
                            Binary::Bits(Bitwise::Right) => if signed { builder.ins().sshr(a, b_val) } else { builder.ins().ushr(a, b_val) },
                            Binary::NotEqual => builder.ins().icmp(IntCC::NotEqual, a, b_val),
                            Binary::Less => builder.ins().icmp(if signed { IntCC::SignedLessThan } else { IntCC::UnsignedLessThan }, a, b_val),
                            Binary::LessEqual => builder.ins().icmp(if signed { IntCC::SignedLessThanOrEqual } else { IntCC::UnsignedLessThanOrEqual }, a, b_val),
                            Binary::Greater => builder.ins().icmp(if signed { IntCC::SignedGreaterThan } else { IntCC::UnsignedGreaterThan }, a, b_val),
                            Binary::GreaterEqual => builder.ins().icmp(if signed { IntCC::SignedGreaterThanOrEqual } else { IntCC::UnsignedGreaterThanOrEqual }, a, b_val),
                            Binary::Add => {
                                if safe_ops.contains(dest) {
                                    builder.ins().iadd(a, b_val)
                                } else {
                                    let (res, ov) = if signed {
                                        builder.ins().sadd_overflow(a, b_val)
                                    } else {
                                        builder.ins().uadd_overflow(a, b_val)
                                    };
                                    let bad = builder.ins().band(taken, ov);
                                    *any_ov = Some(match *any_ov {
                                        Some(prev) => builder.ins().bor(prev, bad),
                                        None => bad,
                                    });
                                    res
                                }
                            }
                            Binary::Subtract => {
                                if safe_ops.contains(dest) {
                                    builder.ins().isub(a, b_val)
                                } else {
                                    let (res, ov) = if signed {
                                        builder.ins().ssub_overflow(a, b_val)
                                    } else {
                                        builder.ins().usub_overflow(a, b_val)
                                    };
                                    let bad = builder.ins().band(taken, ov);
                                    *any_ov = Some(match *any_ov {
                                        Some(prev) => builder.ins().bor(prev, bad),
                                        None => bad,
                                    });
                                    res
                                }
                            }
                            Binary::Multiply => {
                                if safe_ops.contains(dest) {
                                    if let Some(c) = const_ints[right.0].filter(|&c| c > 0 && c.is_power_of_two()) {
                                        builder.ins().ishl_imm(a, c.trailing_zeros() as i64)
                                    } else if let Some(c) = const_ints[left.0].filter(|&c| c > 0 && c.is_power_of_two()) {
                                        builder.ins().ishl_imm(b_val, c.trailing_zeros() as i64)
                                    } else {
                                        builder.ins().imul(a, b_val)
                                    }
                                } else {
                                    let (res, ov) = if signed {
                                        builder.ins().smul_overflow(a, b_val)
                                    } else {
                                        builder.ins().umul_overflow(a, b_val)
                                    };
                                    let bad = builder.ins().band(taken, ov);
                                    *any_ov = Some(match *any_ov {
                                        Some(prev) => builder.ins().bor(prev, bad),
                                        None => bad,
                                    });
                                    res
                                }
                            }
                            Binary::Divide | Binary::Remainder => {
                                super::ops::lower_unchecked_u64_div_rem(
                                    builder,
                                    *b_op,
                                    a,
                                    b_val,
                                    const_ints[right.0],
                                )
                            }
                        }
                    };
                    regs[dest.0] = vec![out];
                }
                _ => unreachable!(),
            }
        }
    }

    fn emit_smart_select(
        builder: &mut FunctionBuilder,
        cond: ClifVal,
        vy: ClifVal,
        vn: ClifVal,
        const_i64: &std::collections::HashMap<ClifVal, u64>,
        bool01: &mut std::collections::HashMap<ClifVal, ClifVal>,
    ) -> ClifVal {
        if vy == vn {
            return vy;
        }
        let ty = builder.func.dfg.value_type(vy);
        let cy = const_i64.get(&vy).copied();
        let cn = const_i64.get(&vn).copied();
        if ty == types::I8 {
            if cy == Some(1) && cn == Some(0) {
                return cond;
            }
            if cy == Some(0) && cn == Some(1) {
                return builder.ins().bxor_imm(cond, 1);
            }
            if cn == Some(0) {
                return builder.ins().band(cond, vy);
            }
            if cy == Some(1) {
                return builder.ins().bor(cond, vn);
            }
            if cy == Some(0) {
                let inv = builder.ins().bxor_imm(cond, 1);
                return builder.ins().band(inv, vn);
            }
            if cn == Some(1) {
                let inv = builder.ins().bxor_imm(cond, 1);
                return builder.ins().bor(inv, vy);
            }
            return builder.ins().select(cond, vy, vn);
        }
        if ty != types::I64 {
            return builder.ins().select(cond, vy, vn);
        }
        if cn == Some(0) {
            if let Some(k) = cy.filter(|&k| k > 1 && k.is_power_of_two()) {
                let u = builder.ins().uextend(types::I64, cond);
                return builder.ins().ishl_imm(u, i64::from(k.trailing_zeros()));
            }
        }
        if cy == Some(0) {
            if let Some(k) = cn.filter(|&k| k > 1 && k.is_power_of_two()) {
                let inv = builder.ins().bxor_imm(cond, 1);
                let u = builder.ins().uextend(types::I64, inv);
                return builder.ins().ishl_imm(u, i64::from(k.trailing_zeros()));
            }
        }
        if cy == Some(1) && cn == Some(0) {
            let u = builder.ins().uextend(types::I64, cond);
            bool01.insert(u, cond);
            return u;
        }
        if cy == Some(0) && cn == Some(1) {
            let inv = builder.ins().bxor_imm(cond, 1);
            let u = builder.ins().uextend(types::I64, inv);
            bool01.insert(u, inv);
            return u;
        }
        if cn == Some(0) {
            if let Some(&by) = bool01.get(&vy) {
                let both = builder.ins().band(cond, by);
                let u = builder.ins().uextend(types::I64, both);
                bool01.insert(u, both);
                return u;
            }
        }
        if cy == Some(1) {
            if let Some(&bn) = bool01.get(&vn) {
                let either = builder.ins().bor(cond, bn);
                let u = builder.ins().uextend(types::I64, either);
                bool01.insert(u, either);
                return u;
            }
        }
        builder.ins().select(cond, vy, vn)
    }

    fn eval_phi(
        node: &RegionNode,
        sources: &[(MirBlock, Reg)],
        builder: &mut FunctionBuilder,
        regs: &[Vec<ClifVal>],
        const_i64: &std::collections::HashMap<ClifVal, u64>,
        bool01: &mut std::collections::HashMap<ClifVal, ClifVal>,
    ) -> ClifVal {
        match node {
            RegionNode::Leaf { pred_block, .. } => {
                let r = sources.iter().find(|(b, _)| *b == *pred_block).unwrap().1;
                regs[r.0][0]
            }
            RegionNode::Jump { next, .. } => eval_phi(next, sources, builder, regs, const_i64, bool01),
            RegionNode::Branch { cond_reg, yes, no, .. } => {
                let vy = eval_phi(yes, sources, builder, regs, const_i64, bool01);
                let vn = eval_phi(no, sources, builder, regs, const_i64, bool01);
                let c = regs[cond_reg.0][0];
                emit_smart_select(builder, c, vy, vn, const_i64, bool01)
            }
            RegionNode::SubDiamond { cont, .. } => eval_phi(cont, sources, builder, regs, const_i64, bool01),
        }
    }

    fn emit_region(
        f: &Function,
        node: &RegionNode,
        taken: ClifVal,
        safe_ops: &HashSet<Reg>,
        const_ints: &mut [Option<u64>],
        const_i64: &mut std::collections::HashMap<ClifVal, u64>,
        bool01: &mut std::collections::HashMap<ClifVal, ClifVal>,
        builder: &mut FunctionBuilder,
        regs: &mut [Vec<ClifVal>],
        any_ov: &mut Option<ClifVal>,
    ) {
        match node {
            RegionNode::Leaf { .. } => {}
            RegionNode::Jump { block, next } => {
                emit_block_ops(f, *block, taken, safe_ops, const_ints, const_i64, builder, regs, any_ov);
                emit_region(f, next, taken, safe_ops, const_ints, const_i64, bool01, builder, regs, any_ov);
            }
            RegionNode::Branch { block, cond_reg, yes, no } => {
                emit_block_ops(f, *block, taken, safe_ops, const_ints, const_i64, builder, regs, any_ov);
                let c = regs[cond_reg.0][0];
                let taken_yes = builder.ins().band(taken, c);
                let not_c = builder.ins().bxor_imm(c, 1);
                let taken_no = builder.ins().band(taken, not_c);
                emit_region(f, yes, taken_yes, safe_ops, const_ints, const_i64, bool01, builder, regs, any_ov);
                emit_region(f, no, taken_no, safe_ops, const_ints, const_i64, bool01, builder, regs, any_ov);
            }
            RegionNode::SubDiamond { block, cond_reg, yes, no, sub_join, cont } => {
                emit_block_ops(f, *block, taken, safe_ops, const_ints, const_i64, builder, regs, any_ov);
                let c = regs[cond_reg.0][0];
                let taken_yes = builder.ins().band(taken, c);
                let not_c = builder.ins().bxor_imm(c, 1);
                let taken_no = builder.ins().band(taken, not_c);
                emit_region(f, yes, taken_yes, safe_ops, const_ints, const_i64, bool01, builder, regs, any_ov);
                emit_region(f, no, taken_no, safe_ops, const_ints, const_i64, bool01, builder, regs, any_ov);
                for op in &f.blocks[*sub_join].operations {
                    let Op::Phi { dest, sources } = op else { break };
                    let vy = eval_phi(yes, sources, builder, regs, const_i64, bool01);
                    let vn = eval_phi(no, sources, builder, regs, const_i64, bool01);
                    regs[dest.0] = vec![emit_smart_select(builder, c, vy, vn, const_i64, bool01)];
                }
                emit_block_ops(f, *sub_join, taken, safe_ops, const_ints, const_i64, builder, regs, any_ov);
                emit_region(f, cont, taken, safe_ops, const_ints, const_i64, bool01, builder, regs, any_ov);
            }
        }
    }

    let taken_yes = root_cond;
    let taken_no = builder.ins().bxor_imm(root_cond, 1);
    let mut any_ov: Option<ClifVal> = None;
    let mut const_i64: std::collections::HashMap<ClifVal, u64> = std::collections::HashMap::new();
    let mut bool01: std::collections::HashMap<ClifVal, ClifVal> = std::collections::HashMap::new();
    emit_region(f, &yes_node, taken_yes, safe_ops, const_ints, &mut const_i64, &mut bool01, builder, regs, &mut any_ov);
    emit_region(f, &no_node, taken_no, safe_ops, const_ints, &mut const_i64, &mut bool01, builder, regs, &mut any_ov);
    if let Some(bad) = any_ov {
        trap_if(builder, bad, fault, FAULT_ARITHMETIC);
    }

    let mut args = Vec::new();
    for (_, sources) in &block_phis[join.0] {
        let vy = eval_phi(&yes_node, sources, builder, regs, &const_i64, &mut bool01);
        let vn = eval_phi(&no_node, sources, builder, regs, &const_i64, &mut bool01);
        args.push(emit_smart_select(builder, root_cond, vy, vn, &const_i64, &mut bool01));
    }

    let has_nonzero_cost = interior.iter().any(|&b| costs[b] != 0);
    let extra_cost = if has_nonzero_cost {
        enum CostExpr {
            Const(u64),
            Dyn(ClifVal),
        }
        impl CostExpr {
            fn into_val(self, builder: &mut FunctionBuilder) -> ClifVal {
                match self {
                    Self::Const(c) => builder.ins().iconst(types::I64, c as i64),
                    Self::Dyn(v) => v,
                }
            }
            fn add_const(self, builder: &mut FunctionBuilder, extra: u64) -> Self {
                if extra == 0 {
                    return self;
                }
                match self {
                    Self::Const(c) => Self::Const(c.saturating_add(extra)),
                    Self::Dyn(v) => Self::Dyn(builder.ins().iadd_imm(v, extra as i64)),
                }
            }
            fn add(self, other: Self, builder: &mut FunctionBuilder) -> Self {
                match (self, other) {
                    (Self::Const(a), Self::Const(b)) => Self::Const(a.saturating_add(b)),
                    (Self::Const(0), x) | (x, Self::Const(0)) => x,
                    (Self::Const(a), Self::Dyn(b)) | (Self::Dyn(b), Self::Const(a)) => {
                        Self::Dyn(builder.ins().iadd_imm(b, a as i64))
                    }
                    (Self::Dyn(a), Self::Dyn(b)) => Self::Dyn(builder.ins().iadd(a, b)),
                }
            }
            fn select(cond: ClifVal, yes: Self, no: Self, builder: &mut FunctionBuilder) -> Self {
                match (yes, no) {
                    (Self::Const(a), Self::Const(b)) if a == b => Self::Const(a),
                    (y, n) => {
                        let yv = y.into_val(builder);
                        let nv = n.into_val(builder);
                        Self::Dyn(builder.ins().select(cond, yv, nv))
                    }
                }
            }
        }
        fn eval_cost(
            node: &RegionNode,
            costs: &[u64],
            builder: &mut FunctionBuilder,
            regs: &[Vec<ClifVal>],
        ) -> CostExpr {
            match node {
                RegionNode::Leaf { cost, .. } => CostExpr::Const(*cost),
                RegionNode::Jump { block, next } => {
                    eval_cost(next, costs, builder, regs).add_const(builder, costs[*block])
                }
                RegionNode::Branch { block, cond_reg, yes, no } => {
                    let cy = eval_cost(yes, costs, builder, regs);
                    let cn = eval_cost(no, costs, builder, regs);
                    CostExpr::select(regs[cond_reg.0][0], cy, cn, builder)
                        .add_const(builder, costs[*block])
                }
                RegionNode::SubDiamond { block, cond_reg, yes, no, sub_join, cont } => {
                    let cy = eval_cost(yes, costs, builder, regs);
                    let cn = eval_cost(no, costs, builder, regs);
                    let sub = CostExpr::select(regs[cond_reg.0][0], cy, cn, builder)
                        .add_const(builder, costs[*block].saturating_add(costs[*sub_join]));
                    let rest = eval_cost(cont, costs, builder, regs);
                    sub.add(rest, builder)
                }
            }
        }
        let cy = eval_cost(&yes_node, costs, builder, regs);
        let cn = eval_cost(&no_node, costs, builder, regs);
        let total = CostExpr::select(root_cond, cy, cn, builder);
        match total {
            CostExpr::Const(0) => None,
            other => Some(other.into_val(builder)),
        }
    } else {
        None
    };

    Some((join, args, interior, extra_cost))
}

/// O(1) open-addressing hash table mapping sparse 64-bit integer keys to
/// compact dense arm indices `0..targets.len()` (or `default_idx` on miss)
/// for Cranelift `br_table` lowering of large dynamic `case`/multi-clause BSTs.
pub(super) const MAX_PARAM_SLOTS: usize = 4;

pub(super) struct DispatchTable {
    mask: u64,
    default_idx: u32,
    slots: Vec<(u64, u32)>,
    params: Vec<[u64; MAX_PARAM_SLOTS]>,
}

impl DispatchTable {
    pub(super) fn new(entries: &[(u64, u32)], default_idx: u32) -> Box<Self> {
        let cap = (entries.len().saturating_mul(2).max(16)).next_power_of_two();
        let mask = (cap - 1) as u64;
        let mut slots = vec![(0u64, u32::MAX); cap];
        for &(key, idx) in entries {
            let mut pos = (Self::hash(key) & mask) as usize;
            while slots[pos].1 != u32::MAX {
                pos = (pos + 1) & (mask as usize);
            }
            slots[pos] = (key, idx);
        }
        Box::new(Self { mask, default_idx, slots, params: Vec::new() })
    }

    pub(super) fn new_param(entries: &[(u64, [u64; MAX_PARAM_SLOTS])]) -> Box<Self> {
        let cap = (entries.len().saturating_mul(2).max(16)).next_power_of_two();
        let mask = (cap - 1) as u64;
        let mut slots = vec![(0u64, u32::MAX); cap];
        let mut params = Vec::with_capacity(entries.len());
        for (i, &(key, vals)) in entries.iter().enumerate() {
            let mut pos = (Self::hash(key) & mask) as usize;
            while slots[pos].1 != u32::MAX {
                pos = (pos + 1) & (mask as usize);
            }
            slots[pos] = (key, i as u32);
            params.push(vals);
        }
        Box::new(Self { mask, default_idx: entries.len() as u32, slots, params })
    }

    #[inline(always)]
    fn hash(key: u64) -> u64 {
        let h = key.wrapping_mul(0x9E37_79B9_7F4A_7C15);
        h ^ (h >> 32)
    }

    #[inline(always)]
    fn lookup(&self, key: u64) -> u32 {
        let mask = self.mask as usize;
        let mut pos = (Self::hash(key) as usize) & mask;
        let slots = self.slots.as_slice();
        loop {
            let (k, v) = unsafe { *slots.get_unchecked(pos) };
            if v == u32::MAX {
                return self.default_idx;
            }
            if k == key {
                return v;
            }
            pos = (pos + 1) & mask;
        }
    }
}

pub(super) extern "C" fn jit_dispatch_lookup(table: *const DispatchTable, key: u64) -> u32 {
    unsafe { (*table).lookup(key) }
}

pub(super) extern "C" fn jit_dispatch_lookup_params(
    table: *const DispatchTable,
    key: u64,
    out: *mut u64,
) -> u8 {
    let tbl = unsafe { &*table };
    let idx = tbl.lookup(key) as usize;
    if idx >= tbl.params.len() {
        return 0;
    }
    let vals = unsafe { *tbl.params.get_unchecked(idx) };
    unsafe {
        std::ptr::copy_nonoverlapping(vals.as_ptr(), out, MAX_PARAM_SLOTS);
    }
    1
}

pub(super) struct ParamFoldPlan {
    pub(super) template_block: MirBlock,
    /// `(op_idx in template_block, slot_idx in 0..MAX_PARAM_SLOTS)`.
    pub(super) const_op_slots: Vec<(usize, usize)>,
    pub(super) param_entries: Vec<(u64, [u64; MAX_PARAM_SLOTS])>,
}

pub(super) struct IntDispatchPlan {
    /// Number of leading ops in the root block to keep before emitting the dispatch lookup.
    pub(super) keep_ops: usize,
    pub(super) scrutinee: Reg,
    pub(super) entries: Vec<(u64, MirBlock)>,
    pub(super) default_block: MirBlock,
    pub(super) param_fold: Option<ParamFoldPlan>,
}

fn scalar_const_bits(v: &Value) -> Option<u64> {
    match v {
        Value::I64(n) => Some(*n as u64),
        Value::U64(n) => Some(*n),
        Value::Bool(b) => Some(u64::from(*b)),
        _ => None,
    }
}

/// Detect when all arms of an `IntDispatchPlan` are structurally identical
/// single-block `Exit::Return` bodies differing only in `1..=MAX_PARAM_SLOTS`
/// scalar `Op::Const` values. Folding them collapses O(N) arm blocks into 1
/// template block + 1 O(1) hash table lookup.
fn try_detect_param_fold(
    func: &Function,
    entries: &[(u64, MirBlock)],
    predecessors: &[usize],
    block_phis: &[Vec<(Reg, Vec<(MirBlock, Reg)>)>],
    costs: &[u64],
) -> Option<ParamFoldPlan> {
    if entries.len() < 32 {
        return None;
    }
    let tmpl_blk = entries[0].1;
    let tmpl = &func.blocks[tmpl_blk.0];
    let tmpl_ret = match tmpl.exit {
        Some(Exit::Return(r)) => r,
        _ => return None,
    };
    if tmpl.operations.is_empty() || tmpl.operations.len() > 32 {
        return None;
    }
    if predecessors[tmpl_blk.0] != 1 || !block_phis[tmpl_blk.0].is_empty() {
        return None;
    }
    let tmpl_cost = costs[tmpl_blk.0];

    // Identify scalar Op::Const positions in template block.
    let mut tmpl_const_ops: Vec<(usize, u64)> = Vec::new();
    let mut tmpl_local: HashSet<Reg> = HashSet::with_capacity(tmpl.operations.len());
    for (op_idx, op) in tmpl.operations.iter().enumerate() {
        if let Op::Const { dest, value } = op {
            if let Some(bits) = scalar_const_bits(value) {
                tmpl_const_ops.push((op_idx, bits));
            }
            tmpl_local.insert(*dest);
        } else {
            for r in defined_register_iter(op) {
                tmpl_local.insert(r);
            }
        }
    }
    if tmpl_const_ops.is_empty() {
        return None;
    }

    let mut varying = vec![false; tmpl_const_ops.len()];
    let mut all_const_vals: Vec<Vec<u64>> = Vec::with_capacity(entries.len());
    all_const_vals.push(tmpl_const_ops.iter().map(|&(_, b)| b).collect());

    let mut seen_blocks = HashSet::with_capacity(entries.len());
    seen_blocks.insert(tmpl_blk.0);

    let mut reg_map: std::collections::HashMap<Reg, Reg> = std::collections::HashMap::with_capacity(tmpl.operations.len());
    for &(_, arm_blk) in &entries[1..] {
        if !seen_blocks.insert(arm_blk.0) {
            return None;
        }
        if predecessors[arm_blk.0] != 1 || !block_phis[arm_blk.0].is_empty() || costs[arm_blk.0] != tmpl_cost {
            return None;
        }
        let arm = &func.blocks[arm_blk.0];
        let arm_ret = match arm.exit {
            Some(Exit::Return(r)) => r,
            _ => return None,
        };
        if arm.operations.len() != tmpl.operations.len() {
            return None;
        }
        reg_map.clear();
        let same_reg = |r_arm: Reg, r_tmpl: Reg, map: &std::collections::HashMap<Reg, Reg>| -> bool {
            if let Some(&mapped) = map.get(&r_arm) {
                mapped == r_tmpl
            } else {
                !tmpl_local.contains(&r_tmpl) && r_arm == r_tmpl
            }
        };
        let mut arm_consts = Vec::with_capacity(tmpl_const_ops.len());
        let mut c_cursor = 0usize;
        for (op_idx, (t_op, a_op)) in tmpl.operations.iter().zip(&arm.operations).enumerate() {
            match (t_op, a_op) {
                (Op::Const { dest: dt, value: vt }, Op::Const { dest: da, value: va }) => {
                    if func.kinds[dt.0] != func.kinds[da.0] { return None; }
                    if c_cursor < tmpl_const_ops.len() && tmpl_const_ops[c_cursor].0 == op_idx {
                        let bits = scalar_const_bits(va)?;
                        if bits != tmpl_const_ops[c_cursor].1 {
                            varying[c_cursor] = true;
                        }
                        arm_consts.push(bits);
                        c_cursor += 1;
                    } else if vt != va {
                        return None;
                    }
                    reg_map.insert(*da, *dt);
                }
                (Op::Binary { dest: dt, op: ot, left: lt, right: rt },
                 Op::Binary { dest: da, op: oa, left: la, right: ra }) => {
                    if ot != oa || func.kinds[dt.0] != func.kinds[da.0]
                        || !same_reg(*la, *lt, &reg_map) || !same_reg(*ra, *rt, &reg_map) {
                        return None;
                    }
                    reg_map.insert(*da, *dt);
                }
                (Op::Unary { dest: dt, op: ot, value: xt },
                 Op::Unary { dest: da, op: oa, value: xa }) => {
                    if ot != oa || func.kinds[dt.0] != func.kinds[da.0] || !same_reg(*xa, *xt, &reg_map) {
                        return None;
                    }
                    reg_map.insert(*da, *dt);
                }
                (Op::Equal { dest: dt, left: lt, right: rt },
                 Op::Equal { dest: da, left: la, right: ra }) => {
                    if !same_reg(*la, *lt, &reg_map) || !same_reg(*ra, *rt, &reg_map) {
                        return None;
                    }
                    reg_map.insert(*da, *dt);
                }
                (Op::Call { dest: dt, name: nt, args: at },
                 Op::Call { dest: da, name: na, args: aa }) => {
                    if nt != na || func.kinds[dt.0] != func.kinds[da.0]
                        || at.len() != aa.len()
                        || !aa.iter().zip(at).all(|(ra, rt)| same_reg(*ra, *rt, &reg_map)) {
                        return None;
                    }
                    reg_map.insert(*da, *dt);
                }
                (Op::Record { dest: dt, fields: ft }, Op::Record { dest: da, fields: fa }) => {
                    if func.kinds[dt.0] != func.kinds[da.0]
                        || ft.len() != fa.len()
                        || !fa.iter().zip(ft).all(|(ra, rt)| same_reg(*ra, *rt, &reg_map)) {
                        return None;
                    }
                    reg_map.insert(*da, *dt);
                }
                (Op::Make { dest: dt, variant: vt, payload: pt },
                 Op::Make { dest: da, variant: va, payload: pa }) => {
                    if vt != va || func.kinds[dt.0] != func.kinds[da.0] { return None; }
                    match (pt, pa) {
                        (None, None) => {}
                        (Some(rt), Some(ra)) if same_reg(*ra, *rt, &reg_map) => {}
                        _ => return None,
                    }
                    reg_map.insert(*da, *dt);
                }
                _ => return None,
            }
        }
        if !same_reg(arm_ret, tmpl_ret, &reg_map) {
            return None;
        }
        all_const_vals.push(arm_consts);
    }

    // Collect varying scalar Op::Const indices.
    let mut const_op_slots: Vec<(usize, usize)> = Vec::new();
    let mut varying_c_indices: Vec<usize> = Vec::new();
    for (ci, &is_var) in varying.iter().enumerate() {
        if is_var {
            if const_op_slots.len() >= MAX_PARAM_SLOTS {
                return None;
            }
            let slot = const_op_slots.len();
            const_op_slots.push((tmpl_const_ops[ci].0, slot));
            varying_c_indices.push(ci);
        }
    }
    if const_op_slots.is_empty() {
        return None;
    }

    let mut param_entries = Vec::with_capacity(entries.len());
    for ((k, _), vals) in entries.iter().zip(all_const_vals.iter()) {
        let mut arr = [0u64; MAX_PARAM_SLOTS];
        for (slot, &ci) in varying_c_indices.iter().enumerate() {
            arr[slot] = vals[ci];
        }
        param_entries.push((*k, arr));
    }

    Some(ParamFoldPlan {
        template_block: tmpl_blk,
        const_op_slots,
        param_entries,
    })
}

fn const_scalar_u64(op: &Op) -> Option<(Reg, u64)> {
    match op {
        Op::Const { dest, value: Value::I64(v) } => Some((*dest, *v as u64)),
        Op::Const { dest, value: Value::U64(v) } => Some((*dest, *v)),
        _ => None,
    }
}

/// Detect large integer BSTs emitted by `celc_mir::nested::emit_int_bst` so
/// Cranelift can lower the entire comparison tree into a single O(1) hash lookup
/// plus a flat `br_table` jump table instead of `O(N)` comparison blocks.
pub(super) fn detect_int_dispatch_tables(
    func: &Function,
    predecessors: &[usize],
    block_phis: &[Vec<(Reg, Vec<(MirBlock, Reg)>)>],
    copies: &std::collections::HashMap<(usize, usize), HashSet<Reg>>,
    costs: &[u64],
) -> (std::collections::HashMap<usize, IntDispatchPlan>, Vec<bool>) {
    let mut plans = std::collections::HashMap::new();
    let mut skipped = vec![false; func.blocks.len()];
    if func.blocks.len() < 64 {
        return (plans, skipped);
    }

    // Helper: parse a root or interior BST node.
    // Returns Some((keep_ops, scrutinee, pivot_key, kind)) where kind is:
    //   0 => pivot split (Less -> left_block, ge_block has Equal -> pivot_target / right_block)
    //   1 => leaf equality (Equal -> target / fallback)
    fn parse_node(
        func: &Function,
        b_idx: usize,
        allow_prefix: bool,
        expected_scrutinee: Option<Reg>,
    ) -> Option<(usize, Reg, u64, bool, MirBlock, MirBlock, Option<(usize, MirBlock, MirBlock)>)> {
        let blk = &func.blocks[b_idx];
        let Some(Exit::Branch { condition, yes, no }) = blk.exit else { return None; };
        let ops = &blk.operations;
        if ops.len() < 2 {
            return None;
        }
        let n = ops.len();
        if !allow_prefix && n != 2 {
            return None;
        }
        let (probe_reg, key) = const_scalar_u64(&ops[n - 2])?;
        match &ops[n - 1] {
            Op::Binary { dest, op: Binary::Less, left, right } if *dest == condition && *right == probe_reg => {
                if let Some(exp) = expected_scrutinee {
                    if *left != exp { return None; }
                }
                if !matches!(func.kinds[left.0], ValueShape::I64 | ValueShape::U64) {
                    return None;
                }
                let ge = &func.blocks[no.0];
                if ge.operations.len() != 1 { return None; }
                let Op::Equal { dest: eq_dest, left: eq_l, right: eq_r } = &ge.operations[0] else { return None; };
                if *eq_l != *left || *eq_r != probe_reg { return None; }
                let Some(Exit::Branch { condition: ge_cond, yes: pivot_target, no: right_block }) = ge.exit else { return None; };
                if *eq_dest != ge_cond { return None; }
                Some((n - 2, *left, key, true, yes, no, Some((no.0, pivot_target, right_block))))
            }
            Op::Equal { dest, left, right } if *dest == condition && *right == probe_reg => {
                if let Some(exp) = expected_scrutinee {
                    if *left != exp { return None; }
                }
                if !matches!(func.kinds[left.0], ValueShape::I64 | ValueShape::U64) {
                    return None;
                }
                Some((n - 2, *left, key, false, yes, no, None))
            }
            _ => None,
        }
    }

    for root_idx in 0..func.blocks.len() {
        if skipped[root_idx] {
            continue;
        }
        let Some((keep_ops, scrutinee, _, is_split, _, _, _)) = parse_node(func, root_idx, true, None) else {
            continue;
        };
        if !is_split {
            continue;
        }
        let mut stack: Vec<(usize, bool)> = vec![(root_idx, true)];
        let mut entries: Vec<(u64, MirBlock)> = Vec::new();
        let mut interior: Vec<usize> = Vec::new();
        let mut default_block: Option<MirBlock> = None;
        let mut valid = true;

        while let Some((b, is_root)) = stack.pop() {
            if !is_root
                && (predecessors[b] != 1 || !block_phis[b].is_empty() || costs[b] != 0) {
                    valid = false;
                    break;
                }
            let Some((_, _, key, split, yes, no, ge_info)) = parse_node(func, b, is_root, Some(scrutinee)) else {
                // Could be a bare Jump(default_block)
                if !is_root && func.blocks[b].operations.is_empty() {
                    if let Some(Exit::Jump(def)) = func.blocks[b].exit {
                        if default_block.is_some_and(|d| d != def) {
                            valid = false;
                            break;
                        }
                        default_block = Some(def);
                        interior.push(b);
                        continue;
                    }
                }
                valid = false;
                break;
            };
            if !is_root {
                interior.push(b);
            }
            if split {
                let (ge_idx, pivot_target, right_block) = ge_info.unwrap();
                if predecessors[ge_idx] != 1 || !block_phis[ge_idx].is_empty() || costs[ge_idx] != 0 {
                    valid = false;
                    break;
                }
                if !block_phis[pivot_target.0].is_empty() || copies.contains_key(&(ge_idx, pivot_target.0)) {
                    valid = false;
                    break;
                }
                interior.push(ge_idx);
                entries.push((key, pivot_target));
                stack.push((right_block.0, false));
                stack.push((yes.0, false));
            } else {
                // Leaf equality: yes = target, no = either check1 (next equality node) or default_block
                if !block_phis[yes.0].is_empty() || copies.contains_key(&(b, yes.0)) {
                    valid = false;
                    break;
                }
                entries.push((key, yes));
                // Check if `no` is a 1-key leaf equality node (the `[(k0, t0), (k1, t1)]` pattern)
                if predecessors[no.0] == 1 && block_phis[no.0].is_empty() && costs[no.0] == 0 {
                    if let Some((_, _, k1, false, t1, def1, None)) = parse_node(func, no.0, false, Some(scrutinee)) {
                        if !block_phis[t1.0].is_empty() || copies.contains_key(&(no.0, t1.0)) {
                            valid = false;
                            break;
                        }
                        interior.push(no.0);
                        entries.push((k1, t1));
                        if default_block.is_some_and(|d| d != def1) {
                            valid = false;
                            break;
                        }
                        default_block = Some(def1);
                        continue;
                    }
                }
                if default_block.is_some_and(|d| d != no) {
                    valid = false;
                    break;
                }
                default_block = Some(no);
            }
        }

        if !valid || entries.len() < 32 {
            continue;
        }
        let Some(def) = default_block else { continue; };
        if !block_phis[def.0].is_empty() {
            continue;
        }
        // Check no duplicate keys
        let mut seen = HashSet::with_capacity(entries.len());
        if !entries.iter().all(|(k, _)| seen.insert(*k)) {
            continue;
        }
        for &b in &interior {
            skipped[b] = true;
        }
        let param_fold = try_detect_param_fold(func, &entries, predecessors, block_phis, costs);
        if param_fold.is_some() {
            for &(_, arm_blk) in &entries[1..] {
                skipped[arm_blk.0] = true;
            }
        }
        plans.insert(root_idx, IntDispatchPlan {
            keep_ops,
            scrutinee,
            entries,
            default_block: def,
            param_fold,
        });
    }

    (plans, skipped)
}

/// Duplicates small, call-free `while i < n` loops that contain unguarded `u64`
/// additions (`i + inv` or `acc + term` with bounded `term`) behind a preheader
/// overflow guard, returning the set of `Op::Binary` destination registers proven
/// overflow-free in the fast version (plus any unconditionally safe `max_term == 1`
/// accumulators).
pub(super) fn version_u64_overflow_guarded_loops(
    func: &mut Function,
    functions: &std::collections::HashMap<&str, &Function>,
) -> HashSet<Reg> {
    if func.blocks.iter().any(|b| b.fault_target.is_some()) {
        return HashSet::new();
    }
    use celc_mir::nested::{operand_iter, BasicBlock};
    use std::collections::{HashMap, VecDeque};

    fn is_remappable_op(op: &Op) -> bool {
        matches!(
            op,
            Op::Const { .. }
                | Op::Clone { .. }
                | Op::Equal { .. }
                | Op::Binary { .. }
                | Op::Unary { .. }
                | Op::Phi { .. }
                | Op::Index { .. }
                | Op::WithIndex { .. }
                | Op::BinaryPush { .. }
                | Op::VecPush { .. }
                | Op::Call { .. }
                | Op::Len { .. }
                | Op::Capacity { .. }
                | Op::Field { .. }
                | Op::Make { .. }
                | Op::Extract { .. }
                | Op::Test { .. }
        )
    }

    fn remap_reg(r: &mut Reg, map: &HashMap<Reg, Reg>) {
        if let Some(&nr) = map.get(r) {
            *r = nr;
        }
    }

    fn remap_op_regs(op: &mut Op, map: &HashMap<Reg, Reg>, block_map: Option<&HashMap<usize, usize>>) {
        match op {
            Op::Const { dest, .. } => remap_reg(dest, map),
            Op::Clone { dest, source }
            | Op::Len { dest, source }
            | Op::Capacity { dest, source }
            | Op::Field { dest, source, .. }
            | Op::Test { dest, source, .. }
            | Op::Extract { dest, source, .. } => {
                remap_reg(dest, map);
                remap_reg(source, map);
            }
            Op::Unary { dest, value, .. } => {
                remap_reg(dest, map);
                remap_reg(value, map);
            }
            Op::Equal { dest, left, right } | Op::Binary { dest, left, right, .. } => {
                remap_reg(dest, map);
                remap_reg(left, map);
                remap_reg(right, map);
            }
            Op::Index { dest, source, index } => {
                remap_reg(dest, map);
                remap_reg(source, map);
                remap_reg(index, map);
            }
            Op::WithIndex { dest, source, index, value } => {
                remap_reg(dest, map);
                remap_reg(source, map);
                remap_reg(index, map);
                remap_reg(value, map);
            }
            Op::BinaryPush { dest, source, value }
            | Op::VecPush { dest, source, value } => {
                remap_reg(dest, map);
                remap_reg(source, map);
                remap_reg(value, map);
            }
            Op::Call { dest, args, .. } => {
                remap_reg(dest, map);
                for a in args {
                    remap_reg(a, map);
                }
            }
            Op::Make { dest, payload, .. } => {
                remap_reg(dest, map);
                if let Some(p) = payload {
                    remap_reg(p, map);
                }
            }
            Op::Phi { dest, sources } => {
                remap_reg(dest, map);
                for (b, s) in sources {
                    if let Some(bm) = block_map {
                        if let Some(&nb) = bm.get(&b.0) {
                            *b = MirBlock(nb);
                        }
                    }
                    remap_reg(s, map);
                }
            }
            _ => {}
        }
    }

    fn replace_uses_in_block(blk: &mut BasicBlock, skip_prefix_ops: usize, map: &HashMap<Reg, Reg>) {
        for op in blk.operations.iter_mut().skip(skip_prefix_ops) {
            match op {
                Op::Const { .. } | Op::MapNew { .. } | Op::BinaryNew { .. } => {}
                Op::Array { elements, .. } | Op::Record { fields: elements, .. } => {
                    for e in elements { remap_reg(e, map); }
                }
                Op::Index { source, index, .. } => { remap_reg(source, map); remap_reg(index, map); }
                Op::WithIndex { source, index, value, .. } => {
                    remap_reg(source, map); remap_reg(index, map); remap_reg(value, map);
                }
                Op::Slice { source, start, end, .. } => {
                    remap_reg(source, map); remap_reg(start, map); remap_reg(end, map);
                }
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
                | Op::Extract { source, .. } => remap_reg(source, map),
                Op::TextConcat { left, right, .. }
                | Op::BinaryConcat { left, right, .. }
                | Op::Equal { left, right, .. }
                | Op::Binary { left, right, .. } => { remap_reg(left, map); remap_reg(right, map); }
                Op::TextSplice { source, start, end, replacement, .. } => {
                    remap_reg(source, map); remap_reg(start, map); remap_reg(end, map); remap_reg(replacement, map);
                }
                Op::TextTruncate { source, length, .. } | Op::VecTruncate { source, length, .. } => {
                    remap_reg(source, map); remap_reg(length, map);
                }
                Op::TextQuery { source, needle, .. } => { remap_reg(source, map); remap_reg(needle, map); }
                Op::MapPut { source, key, value, .. } => {
                    remap_reg(source, map); remap_reg(key, map); remap_reg(value, map);
                }
                Op::MapGet { source, key, .. } | Op::MapRemove { source, key, .. } => {
                    remap_reg(source, map); remap_reg(key, map);
                }
                Op::BinaryPush { source, value, .. }
                | Op::VecPush { source, value, .. }
                | Op::WithField { source, value, .. } => { remap_reg(source, map); remap_reg(value, map); }
                Op::VecNew { capacity, .. } => remap_reg(capacity, map),
                Op::VecInsert { source, index, value, .. } => {
                    remap_reg(source, map); remap_reg(index, map); remap_reg(value, map);
                }
                Op::VecReserve { source, additional, .. } => { remap_reg(source, map); remap_reg(additional, map); }
                Op::VecExtend { source, other, .. } => { remap_reg(source, map); remap_reg(other, map); }
                Op::VecSwap { source, left, right, .. } => {
                    remap_reg(source, map); remap_reg(left, map); remap_reg(right, map);
                }
                Op::VecRemove { source, index, .. } => { remap_reg(source, map); remap_reg(index, map); }
                Op::Make { payload, .. } => { if let Some(p) = payload { remap_reg(p, map); } }
                Op::Unary { value, .. } => remap_reg(value, map),
                Op::Call { args, .. } | Op::CallUnit { args, .. } => {
                    for a in args { remap_reg(a, map); }
                }
                Op::Phi { sources, .. } => {
                    for (_, s) in sources { remap_reg(s, map); }
                }
            }
        }
        match &mut blk.exit {
            Some(Exit::Branch { condition, .. }) => remap_reg(condition, map),
            Some(Exit::Return(r)) => remap_reg(r, map),
            Some(Exit::ReturnCaptured { reply, values }) => {
                if let Some(r) = reply { remap_reg(r, map); }
                for v in values { remap_reg(v, map); }
            }
            _ => {}
        }
    }

    let mut guarded_safe = HashSet::new();
    let mut handled_headers = HashSet::new();

    for _round in 0..4 {
        let nb = func.blocks.len();
        if nb < 3 {
            break;
        }
        let mut all_preds: Vec<Vec<usize>> = vec![Vec::new(); nb];
        for (bi, blk) in func.blocks.iter().enumerate() {
            match blk.exit {
                Some(Exit::Jump(t)) => {
                    if !all_preds[t.0].contains(&bi) { all_preds[t.0].push(bi); }
                }
                Some(Exit::Branch { yes, no, .. }) => {
                    if !all_preds[yes.0].contains(&bi) { all_preds[yes.0].push(bi); }
                    if !all_preds[no.0].contains(&bi) { all_preds[no.0].push(bi); }
                }
                _ => {}
            }
        }
        let predecessors: Vec<usize> = all_preds.iter().map(Vec::len).collect();

        // Compute RPO to detect backedges.
        let mut seen = vec![false; nb];
        let mut order = Vec::with_capacity(nb);
        let mut stack = vec![(0usize, false)];
        while let Some((b, exiting)) = stack.pop() {
            if exiting {
                order.push(b);
                continue;
            }
            if std::mem::replace(&mut seen[b], true) {
                continue;
            }
            stack.push((b, true));
            match func.blocks[b].exit {
                Some(Exit::Jump(t)) => stack.push((t.0, false)),
                Some(Exit::Branch { yes, no, .. }) => {
                    stack.push((no.0, false));
                    stack.push((yes.0, false));
                }
                _ => {}
            }
        }
        order.reverse();
        let mut rpo_pos = vec![usize::MAX; nb];
        for (pos, &b) in order.iter().enumerate() {
            rpo_pos[b] = pos;
        }

        let mut back_preds: Vec<Vec<usize>> = vec![Vec::new(); nb];
        for &b in &order {
            let mut check = |t: usize| {
                if rpo_pos[t] <= rpo_pos[b] {
                    back_preds[t].push(b);
                }
            };
            match func.blocks[b].exit {
                Some(Exit::Jump(t)) => check(t.0),
                Some(Exit::Branch { yes, no, .. }) => {
                    check(yes.0);
                    check(no.0);
                }
                _ => {}
            }
        }

        let mut already_safe = checked_midpoint_ops(func, &predecessors);
        already_safe.extend(checked_induction_ops(func, &predecessors));
        let (u64_safe, u64_ranges) = checked_u64_range_ops(func, functions);
        already_safe.extend(u64_safe);
        already_safe.extend(guarded_safe.iter().copied());

        let mut const_u64: Vec<Option<u64>> = vec![None; func.kinds.len()];
        let mut def_block: Vec<Option<usize>> = vec![None; func.kinds.len()];
        let mut add_defs: HashMap<Reg, (Reg, Reg)> = HashMap::new();
        for (bi, blk) in func.blocks.iter().enumerate() {
            for op in &blk.operations {
                for r in defined_register_iter(op) {
                    def_block[r.0] = Some(bi);
                }
                match op {
                    Op::Const { dest, value: Value::U64(v) } => const_u64[dest.0] = Some(*v),
                    Op::Binary { dest, op: Binary::Add, left, right } if func.kinds[dest.0] == ValueShape::U64 => {
                        add_defs.insert(*dest, (*left, *right));
                    }
                    _ => {}
                }
            }
        }

        let mut versioned_any = false;
        for &h in &order {
            if h == 0 || back_preds[h].is_empty() || handled_headers.contains(&h) {
                continue;
            }
            // Collect natural loop blocks.
            let mut loop_set: HashSet<usize> = HashSet::new();
            loop_set.insert(h);
            let mut q = VecDeque::new();
            for &bp in &back_preds[h] {
                if loop_set.insert(bp) {
                    q.push_back(bp);
                }
            }
            while let Some(b) = q.pop_front() {
                for &p in &all_preds[b] {
                    if loop_set.insert(p) {
                        q.push_back(p);
                    }
                }
            }
            if loop_set.len() > 10 {
                continue;
            }
            let total_ops: usize = loop_set.iter().map(|&b| func.blocks[b].operations.len()).sum();
            if total_ops > 64 {
                continue;
            }

            // Single outside preheader jumping unconditionally to `h`.
            let outside_preds: Vec<usize> = all_preds[h]
                .iter()
                .copied()
                .filter(|p| !loop_set.contains(p))
                .collect();
            if outside_preds.len() != 1 {
                continue;
            }
            let pre = outside_preds[0];
            if func.blocks[pre].exit != Some(Exit::Jump(MirBlock(h))) {
                continue;
            }

            // Check header exits to (body_entry in loop, exit_block outside loop).
            let Some(Exit::Branch { condition, yes: body_entry, no: exit_block }) = func.blocks[h].exit else {
                continue;
            };
            if !loop_set.contains(&body_entry.0) || loop_set.contains(&exit_block.0) {
                continue;
            }
            if all_preds[exit_block.0].len() != 1 {
                continue;
            }

            // Validate single-entry, single-exit, innermost, remappable ops only.
            let mut valid = true;
            for &b in &loop_set {
                if b != h {
                    if !back_preds[b].is_empty() || all_preds[b].iter().any(|p| !loop_set.contains(p)) {
                        valid = false;
                        break;
                    }
                    match func.blocks[b].exit {
                        Some(Exit::Jump(t)) if loop_set.contains(&t.0) => {}
                        Some(Exit::Branch { yes, no, .. })
                            if loop_set.contains(&yes.0) && loop_set.contains(&no.0) => {}
                        _ => {
                            valid = false;
                            break;
                        }
                    }
                }
                if !func.blocks[b].operations.iter().all(is_remappable_op) {
                    valid = false;
                    break;
                }
            }
            if !valid {
                continue;
            }

            // Match header condition `i_phi < n_reg` (U64).
            let mut cmp_match = None;
            for op in &func.blocks[h].operations {
                if let Op::Binary { dest, op: Binary::Less, left, right } = op {
                    if *dest == condition
                        && func.kinds[left.0] == ValueShape::U64
                        && func.kinds[right.0] == ValueShape::U64
                    {
                        cmp_match = Some((*left, *right));
                        break;
                    }
                }
            }
            let Some((i_phi, n_reg)) = cmp_match else { continue; };
            let is_loop_inv = |r: Reg| -> bool {
                def_block[r.0].is_none_or(|b| !loop_set.contains(&b))
            };
            if !is_loop_inv(n_reg) {
                continue;
            }

            // Verify `i_phi` is a step-1 induction Phi in `h`.
            let mut i_init_is_zero = false;
            let mut i_phi_ok = false;
            for op in &func.blocks[h].operations {
                if let Op::Phi { dest, sources } = op {
                    if *dest == i_phi {
                        let mut outside_src = None;
                        let mut back_ok = true;
                        for &(pb, sr) in sources {
                            if pb.0 == pre {
                                outside_src = Some(sr);
                            } else if loop_set.contains(&pb.0) {
                                let step_ok = add_defs.get(&sr).is_some_and(|&(a, b)| {
                                    (a == i_phi && const_u64[b.0] == Some(1))
                                        || (b == i_phi && const_u64[a.0] == Some(1))
                                });
                                if !step_ok {
                                    back_ok = false;
                                    break;
                                }
                            } else {
                                back_ok = false;
                                break;
                            }
                        }
                        if let Some(init_r) = outside_src {
                            if back_ok {
                                i_phi_ok = true;
                                i_init_is_zero = const_u64[init_r.0] == Some(0);
                            }
                        }
                        break;
                    }
                }
            }
            if !i_phi_ok {
                continue;
            }

            let mut sorted_loop: Vec<usize> = loop_set.iter().copied().collect();
            sorted_loop.sort_unstable();

            // Build intra-loop Phi and Clone maps so multi-arm accumulators
            // (e.g. `if c { acc += t1 } else { acc += t2 }`) can be verified soundly.
            let mut loop_phi_defs: HashMap<Reg, Vec<Reg>> = HashMap::new();
            let mut loop_clone_defs: HashMap<Reg, Reg> = HashMap::new();
            for &b in &sorted_loop {
                for op in &func.blocks[b].operations {
                    match op {
                        Op::Phi { dest, sources } if b != h => {
                            loop_phi_defs.insert(*dest, sources.iter().map(|&(_, s)| s).collect());
                        }
                        Op::Clone { dest, source } => {
                            loop_clone_defs.insert(*dest, *source);
                        }
                        _ => {}
                    }
                }
            }

            // Scan for guardable U64 additions inside the loop.
            let mut acc_min_limit: Option<u64> = None;
            let mut fast_guarded_dests: Vec<Reg> = Vec::new();
            let mut always_safe_dests: Vec<Reg> = Vec::new();

            // Case B (single-arm and multi-arm zero-initialized accumulators):
            // If every path from `acc_phi` back to header `h` adds at most `max_term`
            // to `acc_phi`, then after `k <= n` iterations `acc_phi <= n * overall_max`.
            if i_init_is_zero {
                for op in &func.blocks[h].operations {
                    let Op::Phi { dest: acc_phi, sources } = op else { continue; };
                    if func.kinds[acc_phi.0] != ValueShape::U64 || *acc_phi == i_phi {
                        continue;
                    }
                    let mut init_zero = false;
                    let mut back_srcs: Vec<Reg> = Vec::new();
                    let mut header_ok = true;
                    for &(pb, sr) in sources {
                        if pb.0 == pre {
                            init_zero = const_u64[sr.0] == Some(0);
                        } else if loop_set.contains(&pb.0) {
                            back_srcs.push(sr);
                        } else {
                            header_ok = false;
                            break;
                        }
                    }
                    if !header_ok || !init_zero || back_srcs.is_empty() {
                        continue;
                    }
                    let mut work: Vec<Reg> = back_srcs;
                    let mut visited: HashSet<Reg> = HashSet::new();
                    let mut add_leaves: Vec<Reg> = Vec::new();
                    let mut overall_max: u64 = 0;
                    let mut all_valid = true;
                    while let Some(r) = work.pop() {
                        if r == *acc_phi {
                            continue;
                        }
                        if !visited.insert(r) {
                            continue;
                        }
                        if let Some(&orig) = loop_clone_defs.get(&r) {
                            work.push(orig);
                            continue;
                        }
                        if let Some(phi_srcs) = loop_phi_defs.get(&r) {
                            for &ps in phi_srcs {
                                work.push(ps);
                            }
                            continue;
                        }
                        if let Some(&(a, b)) = add_defs.get(&r) {
                            let resolve_clone = |mut x: Reg| -> Reg {
                                let mut steps = 0;
                                while let Some(&orig) = loop_clone_defs.get(&x) {
                                    x = orig;
                                    steps += 1;
                                    if steps > 4 { break; }
                                }
                                x
                            };
                            let term = if resolve_clone(a) == *acc_phi {
                                Some(b)
                            } else if resolve_clone(b) == *acc_phi {
                                Some(a)
                            } else {
                                None
                            };
                            if let Some(term) = term {
                                if let Some((_, max_term)) = u64_ranges.regs[term.0] {
                                    if max_term < u64::MAX {
                                        overall_max = overall_max.max(max_term);
                                        add_leaves.push(r);
                                        continue;
                                    }
                                }
                            }
                        }
                        all_valid = false;
                        break;
                    }
                    if all_valid && !add_leaves.is_empty() {
                        if overall_max <= 1 {
                            for leaf in add_leaves {
                                if !already_safe.contains(&leaf) && !always_safe_dests.contains(&leaf) {
                                    always_safe_dests.push(leaf);
                                }
                            }
                        } else {
                            let lim = u64::MAX / overall_max;
                            let mut added = false;
                            for leaf in add_leaves {
                                if !already_safe.contains(&leaf) && !fast_guarded_dests.contains(&leaf) {
                                    fast_guarded_dests.push(leaf);
                                    added = true;
                                }
                            }
                            if added {
                                acc_min_limit = Some(match acc_min_limit {
                                    Some(prev) => prev.min(lim),
                                    None => lim,
                                });
                            }
                        }
                    }
                }
            }

            #[derive(Clone, Copy, PartialEq, Eq)]
            enum PreheaderGuard {
                AddInv(Reg),
                MaxN(u64),
                MulAddInv { k: u64, inv: Reg },
                SeqLenDiv { seq: Reg, k: u64 },
            }
            let mut pre_guards: Vec<PreheaderGuard> = Vec::new();
            let push_guard = |guards: &mut Vec<PreheaderGuard>, g: PreheaderGuard| {
                if !guards.contains(&g) {
                    guards.push(g);
                }
            };
            if let Some(lim) = acc_min_limit {
                push_guard(&mut pre_guards, PreheaderGuard::MaxN(lim));
            }
            let push_fast = |dests: &mut Vec<Reg>, r: Reg| {
                if !dests.contains(&r) {
                    dests.push(r);
                }
            };

            // Case A: i_phi + inv
            for &b in &sorted_loop {
                for op in &func.blocks[b].operations {
                    let Op::Binary { dest, op: Binary::Add, left, right } = op else { continue; };
                    if func.kinds[dest.0] != ValueShape::U64 || already_safe.contains(dest) {
                        continue;
                    }
                    if *left == i_phi && is_loop_inv(*right) {
                        push_guard(&mut pre_guards, PreheaderGuard::AddInv(*right));
                        push_fast(&mut fast_guarded_dests, *dest);
                    } else if *right == i_phi && is_loop_inv(*left) {
                        push_guard(&mut pre_guards, PreheaderGuard::AddInv(*left));
                        push_fast(&mut fast_guarded_dests, *dest);
                    }
                }
            }

            // Build length-preserving sequence alias map inside this loop (WithIndex + Phi).
            let mut seq_alias: HashMap<Reg, Reg> = HashMap::new();
            let mut seq_len_mutated: HashSet<Reg> = HashSet::new();
            for &b in &sorted_loop {
                for op in &func.blocks[b].operations {
                    match op {
                        Op::WithIndex { dest, source, .. }
                            if matches!(func.kinds[source.0], ValueShape::Vector(_) | ValueShape::Binary) =>
                        {
                            seq_alias.insert(*dest, *source);
                        }
                        Op::VecPush { source, .. } | Op::BinaryPush { source, .. } => {
                            seq_len_mutated.insert(*source);
                        }
                        _ => {}
                    }
                }
            }
            let resolve_seq_alias = |map: &HashMap<Reg, Reg>, mut r: Reg| -> Reg {
                for _ in 0..8 {
                    if let Some(&next) = map.get(&r) {
                        if next == r { break; }
                        r = next;
                    } else {
                        break;
                    }
                }
                r
            };
            for op in &func.blocks[h].operations {
                if let Op::Phi { dest, sources } = op {
                    if matches!(func.kinds[dest.0], ValueShape::Vector(_) | ValueShape::Binary) {
                        let mut outside = None;
                        let mut ok = true;
                        for &(pb, sr) in sources {
                            if pb.0 == pre {
                                outside = Some(sr);
                            } else if loop_set.contains(&pb.0) {
                                let root = resolve_seq_alias(&seq_alias, sr);
                                if root != *dest {
                                    ok = false;
                                    break;
                                }
                            } else {
                                ok = false;
                                break;
                            }
                        }
                        if ok {
                            if let Some(root) = outside {
                                if is_loop_inv(root) && !seq_len_mutated.contains(dest) {
                                    seq_alias.insert(*dest, root);
                                }
                            }
                        }
                    }
                }
            }
            let inv_seq_root = |r: Reg| -> Option<Reg> {
                if !matches!(func.kinds[r.0], ValueShape::Vector(_) | ValueShape::Binary) {
                    return None;
                }
                let root = resolve_seq_alias(&seq_alias, r);
                if is_loop_inv(root) && !seq_len_mutated.contains(&r) && !seq_len_mutated.contains(&root) {
                    Some(root)
                } else {
                    None
                }
            };

            // Collect `mul_dest = i_phi * k` (constant k >= 2),
            // `add_const = mul_dest + c` (constant c), and `rem_n = expr % n_reg`.
            let mut mul_i_const: HashMap<Reg, u64> = HashMap::new();
            let mut affine_i_const: HashMap<Reg, (Reg, u64, u64)> = HashMap::new(); // dest -> (mul_dest, k, c)
            let mut rem_by_n: HashSet<Reg> = HashSet::new();
            for &b in &sorted_loop {
                for op in &func.blocks[b].operations {
                    match op {
                        Op::Binary { dest, op: Binary::Multiply, left, right }
                            if func.kinds[dest.0] == ValueShape::U64 =>
                        {
                            if *left == i_phi {
                                if let Some(k) = const_u64[right.0] {
                                    if k >= 2 { mul_i_const.insert(*dest, k); }
                                }
                            } else if *right == i_phi {
                                if let Some(k) = const_u64[left.0] {
                                    if k >= 2 { mul_i_const.insert(*dest, k); }
                                }
                            }
                        }
                        Op::Binary { dest, op: Binary::Remainder, right, .. }
                            if func.kinds[dest.0] == ValueShape::U64 && *right == n_reg =>
                        {
                            rem_by_n.insert(*dest);
                        }
                        _ => {}
                    }
                }
            }
            for &b in &sorted_loop {
                for op in &func.blocks[b].operations {
                    if let Op::Binary { dest, op: Binary::Add, left, right } = op {
                        if func.kinds[dest.0] == ValueShape::U64 {
                            if let (Some(&k), Some(c)) = (mul_i_const.get(left), const_u64[right.0]) {
                                affine_i_const.insert(*dest, (*left, k, c));
                            } else if let (Some(&k), Some(c)) = (mul_i_const.get(right), const_u64[left.0]) {
                                affine_i_const.insert(*dest, (*right, k, c));
                            }
                        }
                    }
                }
            }

            // Case D: strided sequence indexing `seq[k * i_phi + c]` (0 <= c < k, k >= 2)
            // Single guard `n <= len(seq) / k` proves both arithmetic no-overflow and bounds safety.
            let mut strided_covered_arith: HashSet<Reg> = HashSet::new();
            for &b in &sorted_loop {
                for op in &func.blocks[b].operations {
                    let idx_access = match op {
                        Op::Index { dest, source, index } => Some((*dest, *source, *index)),
                        Op::WithIndex { dest, source, index, .. } => Some((*dest, *source, *index)),
                        _ => None,
                    };
                    let Some((dest, source, index)) = idx_access else { continue; };
                    let Some(seq_root) = inv_seq_root(source) else { continue; };
                    if let Some(&k) = mul_i_const.get(&index) {
                        push_guard(&mut pre_guards, PreheaderGuard::SeqLenDiv { seq: seq_root, k });
                        if !already_safe.contains(&index) {
                            push_fast(&mut fast_guarded_dests, index);
                        }
                        strided_covered_arith.insert(index);
                        push_fast(&mut fast_guarded_dests, dest);
                    } else if let Some(&(mul_r, k, c)) = affine_i_const.get(&index) {
                        if c < k {
                            push_guard(&mut pre_guards, PreheaderGuard::SeqLenDiv { seq: seq_root, k });
                            if !already_safe.contains(&mul_r) {
                                push_fast(&mut fast_guarded_dests, mul_r);
                            }
                            if !already_safe.contains(&index) {
                                push_fast(&mut fast_guarded_dests, index);
                            }
                            strided_covered_arith.insert(mul_r);
                            strided_covered_arith.insert(index);
                            push_fast(&mut fast_guarded_dests, dest);
                        }
                    } else if rem_by_n.contains(&index) {
                        // Case E: `seq[expr % n]` with `n <= len(seq)`
                        push_guard(&mut pre_guards, PreheaderGuard::SeqLenDiv { seq: seq_root, k: 1 });
                        push_fast(&mut fast_guarded_dests, dest);
                    }
                }
            }

            // Case C: `(i_phi * k) + inv` and standalone `i_phi * k` (constant k >= 2)
            let mut mul_covered_by_add: HashSet<Reg> = HashSet::new();
            for &b in &sorted_loop {
                for op in &func.blocks[b].operations {
                    let Op::Binary { dest, op: Binary::Add, left, right } = op else { continue; };
                    if func.kinds[dest.0] != ValueShape::U64
                        || already_safe.contains(dest)
                        || strided_covered_arith.contains(dest)
                    {
                        continue;
                    }
                    let matched = if let Some(&k) = mul_i_const.get(left) {
                        is_loop_inv(*right).then_some((*left, k, *right))
                    } else if let Some(&k) = mul_i_const.get(right) {
                        is_loop_inv(*left).then_some((*right, k, *left))
                    } else {
                        None
                    };
                    if let Some((mul_r, k, inv)) = matched {
                        if let Some(c) = const_u64[inv.0] {
                            push_guard(&mut pre_guards, PreheaderGuard::MaxN((u64::MAX - c) / k));
                        } else {
                            push_guard(&mut pre_guards, PreheaderGuard::MulAddInv { k, inv });
                        }
                        if !already_safe.contains(&mul_r) && !strided_covered_arith.contains(&mul_r) {
                            push_fast(&mut fast_guarded_dests, mul_r);
                        }
                        mul_covered_by_add.insert(mul_r);
                        push_fast(&mut fast_guarded_dests, *dest);
                    }
                }
            }
            for (&mul_r, &k) in &mul_i_const {
                if !already_safe.contains(&mul_r)
                    && !strided_covered_arith.contains(&mul_r)
                    && !mul_covered_by_add.contains(&mul_r)
                {
                    push_guard(&mut pre_guards, PreheaderGuard::MaxN(u64::MAX / k));
                    push_fast(&mut fast_guarded_dests, mul_r);
                }
            }

            // Merge multiple MaxN guards into their minimum.
            let mut min_max_n: Option<u64> = None;
            pre_guards.retain(|g| {
                if let PreheaderGuard::MaxN(lim) = *g {
                    min_max_n = Some(match min_max_n {
                        Some(prev) => prev.min(lim),
                        None => lim,
                    });
                    false
                } else {
                    true
                }
            });
            if let Some(lim) = min_max_n {
                pre_guards.push(PreheaderGuard::MaxN(lim));
            }

            for &r in &always_safe_dests {
                guarded_safe.insert(r);
            }
            handled_headers.insert(h);

            if fast_guarded_dests.is_empty() || pre_guards.is_empty() {
                continue;
            }

            // Duplicate loop blocks for the guarded fast path.
            let mut block_map: HashMap<usize, usize> = HashMap::new();
            let mut reg_map: HashMap<Reg, Reg> = HashMap::new();
            for &b in &sorted_loop {
                let new_b = func.blocks.len() + block_map.len();
                block_map.insert(b, new_b);
                for op in &func.blocks[b].operations {
                    for r in defined_register_iter(op) {
                        let nr = Reg(func.kinds.len());
                        func.kinds.push(func.kinds[r.0].clone());
                        reg_map.insert(r, nr);
                    }
                }
            }
            let fast_h = block_map[&h];
            handled_headers.insert(fast_h);

            let mut fast_blocks_vec: Vec<BasicBlock> = Vec::with_capacity(sorted_loop.len());
            for &b in &sorted_loop {
                let mut cloned_blk = func.blocks[b].clone();
                for op in &mut cloned_blk.operations {
                    remap_op_regs(op, &reg_map, Some(&block_map));
                }
                match &mut cloned_blk.exit {
                    Some(Exit::Jump(t)) => {
                        if let Some(&nt) = block_map.get(&t.0) {
                            *t = MirBlock(nt);
                        }
                    }
                    Some(Exit::Branch { condition, yes, no }) => {
                        remap_reg(condition, &reg_map);
                        if let Some(&ny) = block_map.get(&yes.0) {
                            *yes = MirBlock(ny);
                        }
                        if let Some(&nn) = block_map.get(&no.0) {
                            *no = MirBlock(nn);
                        }
                    }
                    _ => {}
                }
                fast_blocks_vec.push(cloned_blk);
            }
            let fast_block_set: HashSet<usize> = block_map.values().copied().collect();
            func.blocks.extend(fast_blocks_vec);

            // Emit preheader guard block chain.
            let total_guards = pre_guards.len();
            let first_guard_idx = func.blocks.len();
            let mut guard_indices = Vec::with_capacity(total_guards);
            for (gi, &guard) in pre_guards.iter().enumerate() {
                let gb_idx = first_guard_idx + gi;
                guard_indices.push(gb_idx);
                let next_yes = if gi + 1 < total_guards {
                    MirBlock(first_guard_idx + gi + 1)
                } else {
                    MirBlock(fast_h)
                };
                let mut ops = Vec::new();
                let cond_reg = match guard {
                    PreheaderGuard::AddInv(inv) => {
                        let r_max = Reg(func.kinds.len());
                        func.kinds.push(ValueShape::U64);
                        let r_rem = Reg(func.kinds.len());
                        func.kinds.push(ValueShape::U64);
                        let r_ok = Reg(func.kinds.len());
                        func.kinds.push(ValueShape::Bool);
                        ops.push(Op::Const { dest: r_max, value: Value::U64(u64::MAX) });
                        ops.push(Op::Binary { dest: r_rem, op: Binary::Subtract, left: r_max, right: inv });
                        ops.push(Op::Binary { dest: r_ok, op: Binary::LessEqual, left: n_reg, right: r_rem });
                        guarded_safe.insert(r_rem);
                        r_ok
                    }
                    PreheaderGuard::MaxN(lim) => {
                        let r_lim = Reg(func.kinds.len());
                        func.kinds.push(ValueShape::U64);
                        let r_ok = Reg(func.kinds.len());
                        func.kinds.push(ValueShape::Bool);
                        ops.push(Op::Const { dest: r_lim, value: Value::U64(lim) });
                        ops.push(Op::Binary { dest: r_ok, op: Binary::LessEqual, left: n_reg, right: r_lim });
                        r_ok
                    }
                    PreheaderGuard::MulAddInv { k, inv } => {
                        let r_max = Reg(func.kinds.len());
                        func.kinds.push(ValueShape::U64);
                        let r_rem = Reg(func.kinds.len());
                        func.kinds.push(ValueShape::U64);
                        let r_k = Reg(func.kinds.len());
                        func.kinds.push(ValueShape::U64);
                        let r_lim = Reg(func.kinds.len());
                        func.kinds.push(ValueShape::U64);
                        let r_ok = Reg(func.kinds.len());
                        func.kinds.push(ValueShape::Bool);
                        ops.push(Op::Const { dest: r_max, value: Value::U64(u64::MAX) });
                        ops.push(Op::Binary { dest: r_rem, op: Binary::Subtract, left: r_max, right: inv });
                        ops.push(Op::Const { dest: r_k, value: Value::U64(k) });
                        ops.push(Op::Binary { dest: r_lim, op: Binary::Divide, left: r_rem, right: r_k });
                        ops.push(Op::Binary { dest: r_ok, op: Binary::LessEqual, left: n_reg, right: r_lim });
                        guarded_safe.insert(r_rem);
                        guarded_safe.insert(r_lim);
                        r_ok
                    }
                    PreheaderGuard::SeqLenDiv { seq, k } => {
                        let r_len = Reg(func.kinds.len());
                        func.kinds.push(ValueShape::U64);
                        ops.push(Op::Len { dest: r_len, source: seq });
                        let r_lim = if k == 1 {
                            r_len
                        } else {
                            let r_k = Reg(func.kinds.len());
                            func.kinds.push(ValueShape::U64);
                            let r_div = Reg(func.kinds.len());
                            func.kinds.push(ValueShape::U64);
                            ops.push(Op::Const { dest: r_k, value: Value::U64(k) });
                            ops.push(Op::Binary { dest: r_div, op: Binary::Divide, left: r_len, right: r_k });
                            guarded_safe.insert(r_div);
                            r_div
                        };
                        let r_ok = Reg(func.kinds.len());
                        func.kinds.push(ValueShape::Bool);
                        ops.push(Op::Binary { dest: r_ok, op: Binary::LessEqual, left: n_reg, right: r_lim });
                        r_ok
                    }
                };
                func.blocks.push(BasicBlock { operations: ops, exit: Some(Exit::Branch {
                        condition: cond_reg,
                        yes: next_yes,
                        no: MirBlock(h) }),
                    fault_target: None,
                });
            }

            // Redirect preheader -> first guard block.
            func.blocks[pre].exit = Some(Exit::Jump(MirBlock(guard_indices[0])));

            // Patch slow_h Phis: replace `(pre, src)` with `(gb, src)` for each guard block.
            for op in &mut func.blocks[h].operations {
                if let Op::Phi { sources, .. } = op {
                    let mut new_sources = Vec::with_capacity(sources.len() + guard_indices.len());
                    for &(pb, sr) in sources.iter() {
                        if pb.0 == pre {
                            for &gb in &guard_indices {
                                new_sources.push((MirBlock(gb), sr));
                            }
                        } else {
                            new_sources.push((pb, sr));
                        }
                    }
                    *sources = new_sources;
                }
            }

            // Patch fast_h Phis: replace `(pre, src)` with `(last_guard, src)`.
            let last_guard = *guard_indices.last().unwrap();
            for op in &mut func.blocks[fast_h].operations {
                if let Op::Phi { sources, .. } = op {
                    for (pb, _) in sources.iter_mut() {
                        if pb.0 == pre {
                            *pb = MirBlock(last_guard);
                        }
                    }
                }
            }

            // Patch existing Phis in exit_block to include `fast_h`.
            for op in &mut func.blocks[exit_block.0].operations {
                if let Op::Phi { sources, .. } = op {
                    if let Some(&(_, sr)) = sources.iter().find(|(pb, _)| pb.0 == h) {
                        let fast_sr = reg_map.get(&sr).copied().unwrap_or(sr);
                        sources.push((MirBlock(fast_h), fast_sr));
                    }
                }
            }

            // Find any loop-defined registers used outside both loop versions and merge them at exit_block.
            let mut live_out: Vec<Reg> = Vec::new();
            let mut live_out_seen: HashSet<Reg> = HashSet::new();
            for (bi, blk) in func.blocks.iter().enumerate() {
                if loop_set.contains(&bi) || fast_block_set.contains(&bi) || guard_indices.contains(&bi) {
                    continue;
                }
                for op in &blk.operations {
                    if matches!(op, Op::Phi { .. }) && bi == exit_block.0 {
                        continue;
                    }
                    for r in operand_iter(op) {
                        if reg_map.contains_key(&r) && live_out_seen.insert(r) {
                            live_out.push(r);
                        }
                    }
                }
                match &blk.exit {
                    Some(Exit::Branch { condition, .. }) if reg_map.contains_key(condition) => {
                        if live_out_seen.insert(*condition) { live_out.push(*condition); }
                    }
                    Some(Exit::Return(r)) if reg_map.contains_key(r) => {
                        if live_out_seen.insert(*r) { live_out.push(*r); }
                    }
                    Some(Exit::ReturnCaptured { reply, values }) => {
                        for r in reply.iter().chain(values.iter()) {
                            if reg_map.contains_key(r) && live_out_seen.insert(*r) {
                                live_out.push(*r);
                            }
                        }
                    }
                    _ => {}
                }
            }
            if !live_out.is_empty() {
                let mut merge_map: HashMap<Reg, Reg> = HashMap::new();
                let mut new_phis: Vec<Op> = Vec::with_capacity(live_out.len());
                for r in live_out {
                    let r_merged = Reg(func.kinds.len());
                    func.kinds.push(func.kinds[r.0].clone());
                    merge_map.insert(r, r_merged);
                    new_phis.push(Op::Phi {
                        dest: r_merged,
                        sources: vec![(MirBlock(h), r), (MirBlock(fast_h), reg_map[&r])],
                    });
                }
                let added = new_phis.len();
                let mut existing = std::mem::take(&mut func.blocks[exit_block.0].operations);
                new_phis.append(&mut existing);
                func.blocks[exit_block.0].operations = new_phis;

                for (bi, blk) in func.blocks.iter_mut().enumerate() {
                    if loop_set.contains(&bi) || fast_block_set.contains(&bi) || guard_indices.contains(&bi) {
                        continue;
                    }
                    let skip = if bi == exit_block.0 { added } else { 0 };
                    replace_uses_in_block(blk, skip, &merge_map);
                }
            }

            for r in fast_guarded_dests {
                guarded_safe.insert(reg_map[&r]);
            }
            for r in always_safe_dests {
                if let Some(&fr) = reg_map.get(&r) {
                    guarded_safe.insert(fr);
                }
            }
            versioned_any = true;
            break;
        }
        if !versioned_any {
            break;
        }
    }

    guarded_safe
}
