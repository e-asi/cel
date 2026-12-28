use crate::nested::{defined_register_iter, operand_iter, Block, Exit, Function, Op, Reg};
use crate::sum_layout::{Value, ValueShape};
use std::collections::HashMap;

/// Find empty Vec constructions which overwrite a frame-private buffer. On
/// every edge only the latest vector SSA value may be read or passed to a
/// Phi. A saved alias, escaping handle, or ambiguous join disables reuse.
pub fn private_vec_resets(f: &Function) -> Option<HashMap<Reg, Reg>> {
    let mut vector_shapes = f
        .kinds
        .iter()
        .filter(|s| matches!(s, ValueShape::Vector(_)));
    let shape = vector_shapes.next()?;
    if vector_shapes.any(|s| s != shape)
        || f.parameters.iter().any(|r| &f.kinds[r.0] == shape)
        || !matches!(shape, ValueShape::Vector(e) if e.is_copy_value())
    {
        return None;
    }
    let vector = |r: Reg| &f.kinds[r.0] == shape;
    let ops = || f.blocks.iter().flat_map(|b| &b.operations);
    if ops()
        .filter(|op| matches!(op, Op::VecNew { .. }))
        .take(2)
        .count()
        < 2
    {
        return None;
    }
    let mut zero = vec![false; f.kinds.len()];
    let mut aliases: Vec<Reg> = (0..f.kinds.len()).map(Reg).collect();
    for op in ops() {
        if let Op::Const {
            dest,
            value: Value::U64(0) | Value::I64(0),
        } = op
        {
            zero[dest.0] = true;
        }
        // Loop-invariant bindings often pass unchanged through a self Phi.
        if let Op::Phi { dest, sources } = op {
            let mut incoming = sources.iter().map(|(_, r)| *r).filter(|r| r != dest);
            if let Some(first) = incoming.next() {
                if incoming.all(|r| r == first) {
                    aliases[dest.0] = first;
                }
            }
        }
    }
    let same = |mut a: Reg, mut b: Reg| {
        for _ in 0..f.blocks.len() {
            if a == b {
                return true;
            }
            let next = (aliases[a.0], aliases[b.0]);
            if next == (a, b) {
                return false;
            }
            (a, b) = next;
        }
        a == b
    };
    let mut resets = HashMap::new();
    let mut entry = vec![None; f.blocks.len()];
    let mut work = vec![(Block(0), None, None)];
    while let Some((block, pred, mut current)) = work.pop() {
        let body = &f.blocks[block.0];
        let mut vector_phi = false;
        for op in body
            .operations
            .iter()
            .take_while(|op| matches!(op, Op::Phi { .. }))
        {
            let Op::Phi { dest, sources } = op else {
                unreachable!()
            };
            if !vector(*dest) {
                continue;
            }
            let expected = sources.iter().find(|(from, _)| Some(*from) == pred)?.1;
            if vector_phi || !current.is_some_and(|r| same(r, expected)) {
                return None;
            }
            vector_phi = true;
            current = Some(*dest);
        }
        if let Some(previous) = entry[block.0] {
            if previous != current {
                return None;
            }
            continue;
        }
        entry[block.0] = Some(current);
        for op in &body.operations {
            match op {
                Op::Phi { .. } => {}
                Op::VecNew { dest, capacity } if zero[capacity.0] => {
                    if let Some(old) = current {
                        resets.insert(*dest, old);
                    }
                    current = Some(*dest);
                }
                Op::VecPush { dest, source, .. } if current.is_some_and(|r| same(r, *source)) => {
                    current = Some(*dest)
                }
                Op::Len { source, .. } | Op::Capacity { source, .. } | Op::Index { source, .. }
                    if current.is_some_and(|r| same(r, *source)) => {}
                _ if operand_iter(op)
                    .chain(defined_register_iter(op))
                    .any(vector) =>
                {
                    return None
                }
                _ => {}
            }
        }
        let mut visit = |target| work.push((target, Some(block), current));
        if let Some(ft) = body.fault_target {
            visit(ft);
        }
        match body.exit.as_ref()? {
            Exit::Jump(b) => visit(*b),
            Exit::Branch { yes, no, .. } => {
                visit(*no);
                visit(*yes);
            }
            Exit::Return(r) if vector(*r) => return None,
            Exit::ReturnCaptured { .. } => return None,
            _ => {}
        }
    }
    Some(resets)
}
