//! Register access and exact prefix reduction charges shared by the two full-block emitters.
use super::*;

#[derive(Clone, Copy)]
pub(super) struct RegisterFile<'a> {
    pub(super) base: V,
    pub(super) slots: &'a [Slot],
    pub(super) indices: &'a [Option<usize>],
}
pub(super) enum Cache {
    Local(Vec<Option<V>>),
    Loop,
}
impl RegisterFile<'_> {
    // Variable 5 is reserved for the single-counter `slice_fuel` in funded loops.
    pub(super) fn variable(index: usize) -> Variable {
        Variable::from_u32(6 + index as u32)
    }
    pub(super) fn const_rhs(self, reg: Reg, cache: &Cache) -> Option<u64> {
        match cache {
            Cache::Loop => self.slots[self.indices[reg.0].unwrap()].literal,
            Cache::Local(_) => None,
        }
    }
    pub(super) fn read(self, b: &mut FunctionBuilder, reg: Reg, cache: &Cache) -> V {
        let index = self.indices[reg.0].unwrap();
        match cache {
            Cache::Local(values) => {
                values[index].unwrap_or_else(|| word(b, self.base, self.slots[index]))
            }
            Cache::Loop => match self.slots[index].literal {
                Some(bits) => b.ins().iconst(types::I64, bits as i64),
                None => b.use_var(Self::variable(index)),
            },
        }
    }
    pub(super) fn write(self, b: &mut FunctionBuilder, reg: Reg, value: V, cache: &mut Cache) {
        let index = self.indices[reg.0].unwrap();
        match cache {
            Cache::Local(values) => {
                values[index] = Some(value);
                store(b, self.base, self.slots[index], value);
            }
            Cache::Loop if self.slots[index].literal.is_some() => (),
            Cache::Loop => b.def_var(Self::variable(index), value),
        }
    }
    pub(super) fn flush_loop(self, b: &mut FunctionBuilder, written_slots: &[usize]) {
        for &index in written_slots {
            let value = b.use_var(Self::variable(index));
            store(b, self.base, self.slots[index], value);
        }
    }
}

// Unified reduction charge: both total fuel and slice quantum debit the exact
// same compile-time reduction count.
#[derive(Clone, Copy, Default, PartialEq)]
pub(super) struct Charge {
    pub(super) cost: i64,
}
impl Charge {
    pub(super) fn add(self, rhs: Self) -> Self {
        Self {
            cost: self.cost + rhs.cost,
        }
    }
    pub(super) fn sub(self, rhs: Self) -> Self {
        Self {
            cost: self.cost - rhs.cost,
        }
    }
    pub(super) fn min(self, rhs: Self) -> Self {
        Self {
            cost: self.cost.min(rhs.cost),
        }
    }
    pub(super) fn debit_single(self, b: &mut FunctionBuilder, slice_fuel: Variable) {
        if self.cost != 0 {
            let fuel = b.use_var(slice_fuel);
            let left = b.ins().iadd_imm(fuel, -self.cost);
            b.def_var(slice_fuel, left);
        }
    }
    pub(super) fn debit(self, b: &mut FunctionBuilder, met: &Meter) {
        if self.cost != 0 {
            let fuel = b.use_var(met.fuel);
            let fuel = b.ins().iadd_imm(fuel, -self.cost);
            b.def_var(met.fuel, fuel);
            let q = b.use_var(met.quantum);
            let q = b.ins().iadd_imm(q, -self.cost);
            b.def_var(met.quantum, q);
        }
    }
}

pub(super) fn sync_slice_fuel(
    b: &mut FunctionBuilder,
    met: &Meter,
    slice_fuel: Variable,
    granted: V,
) {
    let left = b.use_var(slice_fuel);
    let used = b.ins().isub(granted, left);
    let rem = b.use_var(met.fuel);
    let rem = b.ins().isub(rem, used);
    b.def_var(met.fuel, rem);
    let q = b.use_var(met.quantum);
    let used32 = b.ins().ireduce(types::I32, used);
    let q = b.ins().isub(q, used32);
    b.def_var(met.quantum, q);
}

#[derive(Clone, Copy)]
pub(super) struct BatchCost {
    pub(super) reduction: u64,
}
impl BatchCost {
    pub(super) fn entry(self) -> Charge {
        Charge {
            cost: self.reduction as i64,
        }
    }
}

pub(super) struct BatchEmitter<'a> {
    pub(super) f: &'a Function,
    pub(super) plans: &'a [Option<LoopBlock>],
    pub(super) file: RegisterFile<'a>,
    pub(super) meter: &'a Meter,
    pub(super) reductions: &'a [u64],
    pub(super) cancel: V,
    pub(super) emit_ctx: EmitCtx<'a>,
}
impl BatchEmitter<'_> {
    pub(super) fn emit(
        &self,
        b: &mut FunctionBuilder,
        i: usize,
        mut cache: Cache,
        carried: Charge,
        single_fuel: Option<(Variable, V, &[usize], Variable)>,
    ) -> Result<Charge, String> {
        let block_id = i;
        let phis = self.plans[i].as_ref().unwrap().phis;
        let ops = &self.f.blocks[i].operations[phis..];
        let cost = BatchCost {
            reduction: self.reductions[i],
        };
        let met = self.meter;
        if single_fuel.is_none() {
            let peak = b.ins().iconst(types::I32, 3);
            b.def_var(met.touched, peak);
        }
        let charged = carried.add(cost.entry());
        let mut faults = Vec::new();
        for (i, op) in ops.iter().enumerate() {
            let (dest, value, fault) = emit_word_op(
                b,
                self.f,
                op,
                met.done,
                &self.emit_ctx,
                |b, reg| self.file.read(b, reg, &cache),
                |reg| self.file.const_rhs(reg, &cache),
            )?;
            self.file.write(b, dest, value, &mut cache);
            if let Some(fault) = fault {
                faults.push((fault, i, charged));
            }
        }
        // Cancellation is polled at loop headers (funded) and block entries (local batch).
        // Each batch covers at most 32 pure scalar ops, matching the host's poll cadence.
        if !faults.is_empty() {
            let cont = b.create_block();
            b.ins().jump(cont, &[]);
            for (fault, i, prefix) in faults {
                let (block, exit_code) = match fault {
                    OpFault::Arithmetic(blk) => (blk, ARITHMETIC),
                    OpFault::SideExit(blk) => (blk, READY),
                };
                b.switch_to_block(block);
                b.set_cold_block(block);
                if let Some((slice_fuel, granted, written_slots, current)) = single_fuel {
                    let pos = b.ins().iconst(types::I32, block_id as i64);
                    b.def_var(current, pos);
                    self.file.flush_loop(b, written_slots);
                    prefix.debit_single(b, slice_fuel);
                    sync_slice_fuel(b, met, slice_fuel, granted);
                } else {
                    prefix.debit(b, met);
                }
                met.position(b, Some(phis + i));
                let code = b.ins().iconst(types::I32, i64::from(exit_code));
                b.ins().jump(met.done, &[code]);
            }
            b.switch_to_block(cont);
        }
        Ok(charged)
    }
}
