//! Guest reductions for both native and cooperative lowering. Between an entry
//! or loop header and the next such header, all edges run forward in RPO.
use celc_mir::{
    nested::{Exit, Function, Op},
    sum_layout::ValueShape,
};

/// Compile-time-only diagnostic switch (`CEL_JIT_DIAG=1`). Never checked on
/// hot runtime loops; adds zero overhead to generated JIT code.
pub(crate) fn diag_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var("CEL_JIT_DIAG")
            .ok()
            .is_some_and(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "yes" | "on"))
    })
}

pub(crate) struct Schedule {
    pub order: Vec<usize>,
    pub headers: Vec<bool>,
    pub costs: Vec<u64>,
}

#[derive(Clone, Copy)]
pub(crate) struct Reduction {
    pub base: u64,
    pub extra: ExtraCost,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ExtraCost {
    None,
    Operands,
    InPlaceIndex,
    ValueCall,
}

impl Reduction {
    pub(crate) fn needs_budget(self) -> bool {
        self.base != 0 || self.extra != ExtraCost::None
    }

    /// Only use this at sites that consume the source register.
    pub(crate) fn owned_update(f: &Function, op: &Op) -> Self {
        if in_place_scalar_index(f, op) {
            Self { base: 0, extra: ExtraCost::InPlaceIndex }
        } else {
            Self { base: 0, extra: ExtraCost::Operands }
        }
    }
}

pub(crate) fn scalar_sequence(shape: &ValueShape) -> bool {
    match shape {
        ValueShape::Vector(element) | ValueShape::Array(element, _) | ValueShape::Slice(element) =>
            crate::eval::fixed_scalar(element),
        _ => false,
    }
}

fn in_place_scalar_index(f: &Function, op: &Op) -> bool {
    matches!(op, Op::WithIndex { source, value, .. }
        if scalar_sequence(&f.kinds[source.0]) && crate::eval::fixed_scalar(&f.kinds[value.0]))
}

impl ExtraCost {
    pub(crate) fn for_operation(f: &Function, op: &Op, actor: bool) -> Self {
        if !fixed_instruction(f, op) {
            return Self::Operands;
        }
        if actor {
            if let Op::Call { name, args, .. } | Op::CallUnit { name, args } = op {
                if celc_parser::value_builtins::ValueBuiltin::from_name(name).is_some() {
                    // Value-returning builtins charge typed input work in the async host.
                    return if matches!(op, Op::Call { .. }) { Self::ValueCall } else { Self::None };
                }
                let copy_work = args.iter().try_fold(0u64, |sum, r| {
                    sum.checked_add(constant_work(&f.kinds[r.0])?)
                });
                if copy_work.is_none_or(|total| total > 8) {
                    return Self::Operands;
                }
            }
        }
        Self::None
    }
}

pub(crate) fn block_cost(ops: &[Op]) -> u64 {
    2 + ops
        .iter()
        .filter(|op| !matches!(op, Op::Phi { .. }))
        .count() as u64
}

pub(crate) fn ordinary(f: &Function) -> bool {
    !f.recoverable && f.captures.is_empty()
}

/// Recognize small fixed-size aggregates during compilation.
pub(crate) fn constant_work(shape: &ValueShape) -> Option<u64> {
    match shape {
        _ if crate::eval::fixed_scalar(shape) => Some(1),
        ValueShape::Struct { fields, .. } if !crate::cranelift_jit::contains_carrier(shape) => {
            fields
                .iter()
                .try_fold(1u64, |n, (_, field)| n.checked_add(constant_work(field)?))
        }
        ValueShape::Array(element, len) => constant_work(element)?
            .checked_mul(*len as u64)?
            .checked_add(1),
        _ => None,
    }
}

/// Dynamic copies and bulk primitives are charged separately from the guest
/// control-flow region. An inspection of a length or sum tag is constant work.
pub(crate) fn fixed_instruction(f: &Function, op: &Op) -> bool {
    let small = |r: celc_mir::nested::Reg| constant_work(&f.kinds[r.0]).is_some_and(|n| n <= 8);
    match op {
        Op::Len { .. }
        | Op::Capacity { .. }
        | Op::Test { .. }
        | Op::MapNew { .. }
        | Op::BinaryNew { .. } => true,
        Op::Phi { dest, .. } => match &f.kinds[dest.0] {
            ValueShape::Result(ok, err) => [ok, err].iter().all(|arm| constant_work(arm).is_some_and(|n| n < 8)),
            _ => small(*dest),
        },
        Op::Const { dest, .. }
        | Op::Clone { dest, .. }
        | Op::Record { dest, .. }
        | Op::Field { dest, .. }
        | Op::Extract { dest, .. }
        | Op::WithField { dest, .. } => small(*dest),
        Op::Make { payload, .. } => payload.is_none_or(small),
        Op::Equal { left, .. } | Op::Binary { left, .. } => small(*left),
        Op::Unary { .. } => true,
        Op::Index { source, dest, .. } => {
            matches!(
                f.kinds[source.0],
                ValueShape::Binary
                    | ValueShape::Array(_, _)
                    | ValueShape::Slice(_)
                    | ValueShape::Vector(_)
            ) && small(*dest)
        }
        Op::Call { name, .. } | Op::CallUnit { name, .. } => {
            celc_mir::nested::exc_intrinsic_signature(name).is_some()
                || celc_parser::value_builtins::ValueBuiltin::from_name(name).is_some()
                || (!celc_mir::heap_codec::is_builtin(name)
                    && !crate::cranelift_jit::is_host_call(name))
        }
        _ => false,
    }
}

impl Schedule {
    pub fn new(f: &Function, fixed: bool) -> Self {
        let mut seen = vec![false; f.blocks.len()];
        let mut order = Vec::new();
        let mut pending = vec![(0, false)];
        while let Some((i, exiting)) = pending.pop() {
            if exiting {
                order.push(i);
                continue;
            }
            if std::mem::replace(&mut seen[i], true) {
                continue;
            }
            pending.push((i, true));
            if let Some(ft) = f.blocks[i].fault_target {
                pending.push((ft.0, false));
            }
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
        let mut position = vec![0; seen.len()];
        for (p, &i) in order.iter().enumerate() {
            position[i] = p;
        }
        let mut headers = vec![false; seen.len()];
        let mut needs_loop_charge = vec![false; seen.len()];
        headers[0] = true;
        for &i in &order {
            // Every traversal of a back edge from this block has already
            // entered the callee, including when its body was inlined.
            let mut calls_guest = None;
            let mut edge = |j| {
                if position[j] <= position[i] {
                    headers[j] = true;
                    if fixed && j != 0 {
                        let charged = calls_guest.get_or_insert_with(|| {
                            f.blocks[i].operations.iter().any(|op| match op {
                                Op::Call { name, .. } | Op::CallUnit { name, .. } => {
                                    !celc_mir::codecs::is_builtin(name)
                                        && !crate::cranelift_jit::is_host_call(name)
                                        && crate::nif::parse_nif_callee(name).is_none()
                                }
                                _ => false,
                            })
                        });
                        needs_loop_charge[j] |= !*charged;
                    }
                }
            };
            if let Some(ft) = f.blocks[i].fault_target {
                edge(ft.0);
            }
            match f.blocks[i].exit {
                Some(Exit::Jump(t)) => edge(t.0),
                Some(Exit::Branch { yes, no, .. }) => {
                    edge(yes.0);
                    edge(no.0);
                }
                _ => {}
            }
        }
        let mut costs = vec![0; seen.len()];
        for &i in order.iter().rev() {
            let tail = |j: usize| if fixed && !headers[j] { costs[j] } else { 0 };
            let mut rest = match f.blocks[i].exit {
                Some(Exit::Jump(t)) => tail(t.0),
                Some(Exit::Branch { yes, no, .. }) => tail(yes.0).max(tail(no.0)),
                _ => 0,
            };
            if let Some(ft) = f.blocks[i].fault_target {
                rest = rest.max(tail(ft.0));
            }
            costs[i] = block_cost(&f.blocks[i].operations) + rest;
        }
        for (i, cost) in costs.iter_mut().enumerate() {
            if !headers[i] {
                *cost = 0;
            } else if fixed {
                // Short functions and loop iterations cost one reduction.
                // Price unusually long straight-line regions at compile time.
                *cost = cost.div_ceil(32);
                if i != 0 && *cost == 1 && !needs_loop_charge[i] {
                    *cost = 0;
                }
            }
        }
        Self {
            order,
            headers,
            costs,
        }
    }
}
