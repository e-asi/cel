use std::collections::{HashMap, HashSet};
use celc_mir::nested::{defined_register_iter, Exit, Function, Op, Reg};
use celc_mir::sum_layout::ValueShape;

/// Reuse a previously checked sequence's base and length. Every incoming
/// path must pass the same Len with no intervening mutation. Visiting a
/// backedge twice is unnecessary while walking this read-only region.
pub(super) fn index_views(f: &Function, functions: &HashMap<&str, &Function>) -> HashMap<Reg, Reg> {
    let mut incoming = vec![Vec::new(); f.blocks.len()];
    let mut alias: Vec<_> = (0..f.kinds.len()).map(Reg).collect();
    for (b, block) in f.blocks.iter().enumerate() {
        match block.exit {
            Some(Exit::Jump(t)) => incoming[t.0].push(b),
            Some(Exit::Branch { yes, no, .. }) => {
                incoming[yes.0].push(b);
                incoming[no.0].push(b);
            }
            _ => {}
        }
        if let Some(ft) = block.fault_target {
            incoming[ft.0].push(b);
        }
        for op in &block.operations {
            if let Op::Phi { dest, sources } = op {
                let mut other = sources.iter().map(|(_, r)| *r).filter(|r| r != dest);
                if let Some(first) = other.next() {
                    if other.all(|r| r == first) {
                        alias[dest.0] = first;
                    }
                }
            }
        }
    }
    let root = |mut r: Reg| {
        for _ in 0..16 {
            if alias[r.0] == r {
                break;
            }
            r = alias[r.0];
        }
        r
    };
    let mut views = HashMap::new();
    let mut budget = 65536usize;
    for (b, block) in f.blocks.iter().enumerate() {
        'index: for (i, op) in block.operations.iter().enumerate() {
            let Op::Index { dest, source, .. } = op else {
                continue;
            };
            if !matches!(
                &f.kinds[source.0],
                ValueShape::Vector(_)
                    | ValueShape::Slice(_)
                    | ValueShape::Binary
            ) && !matches!(&f.kinds[source.0], ValueShape::Array(e, n) if !super::is_inline_array(e, *n))
            {
                continue;
            }
            let owner = root(*source);
            let mut pending = vec![(b, i)];
            let mut seen = HashSet::new();
            let mut found = None;
            while let Some((current, end)) = pending.pop() {
                if !seen.insert((current, end)) {
                    continue;
                }
                if budget == 0 {
                    return views;
                }
                budget -= 1;
                let mut reached = false;
                for candidate in f.blocks[current].operations[..end].iter().rev() {
                    if budget == 0 {
                        return views;
                    }
                    budget -= 1;
                    match candidate {
                        Op::Len {
                            dest: len,
                            source: base,
                        } if root(*base) == owner => {
                            if found.replace(*len).is_some_and(|old| old != *len) {
                                continue 'index;
                            }
                            reached = true;
                            break;
                        }
                        _ if defined_register_iter(candidate).any(|reg| reg == owner) => {
                            continue 'index
                        }
                        Op::Index { dest, .. } if f.kinds[dest.0].is_copy_value() => {}
                        Op::Phi { .. }
                        | Op::Const { .. }
                        | Op::Len { .. }
                        | Op::Binary { .. }
                        | Op::Unary { .. }
                        | Op::Record { .. }
                        | Op::Field { .. }
                        | Op::WithField { .. }
                        | Op::Make { .. }
                        | Op::Test { .. }
                        | Op::Extract { .. }
                        | Op::Equal { .. } => {}
                        Op::Clone { dest, .. } if f.kinds[dest.0].is_copy_value() => {}
                        Op::Call { name, .. }
                            if name.contains("std_list__cons")
                                || functions
                                    .get(name.as_str())
                                    .is_some_and(|leaf| super::lower::inline_scalar_leaf(leaf)) => {}
                        _ => continue 'index,
                    }
                }
                if !reached {
                    if current == 0 || incoming[current].is_empty() {
                        continue 'index;
                    }
                    pending.extend(
                        incoming[current]
                            .iter()
                            .map(|&p| (p, f.blocks[p].operations.len())),
                    );
                }
            }
            if let Some(len) = found {
                views.insert(*dest, len);
            }
        }
    }
    views
}
