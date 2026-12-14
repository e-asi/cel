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
            bound,
            carries: carries.into_iter().map(Option::unwrap_or_default).collect(),
            used_slots,
            written_slots,
        })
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
        bound,
        carries,
        used_slots,
        written_slots,
    }) = Region::plan(f, plans, file.indices, file.slots.len(), batches.reductions)
    else {
        return Ok(precise);
    };
    let hot: Vec<_> = plans
        .iter()
        .enumerate()
        .zip(&active)
        .map(|((i, plan), &enabled)| {
            enabled.then(|| {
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
    for (i, block) in f.blocks.iter().enumerate().filter(|(i, _)| active[*i]) {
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
                let debit = if stays_hot { total.sub(carries[to.0]) } else { total };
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
                let test = file.read(b, *condition, &Cache::Loop);
                let mut fixups = Vec::new();
                let mut branch_edge = |b: &mut FunctionBuilder, j| -> Result<_, String> {
                    let (target, args, stays_hot) = edge(b, j)?;
                    let pending = if stays_hot { total.sub(carries[j]) } else { total };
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
