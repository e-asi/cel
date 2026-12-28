//! Host for ordinary, metered Cranelift frames and Shell root-return snapshots.
use super::*;
use crate::resumable_jit::{Body, Host, Stop};
use crate::Completed;

impl Program {
    pub(super) fn prepare_resumable(&self, entry: &str) -> Result<(), Error> {
        self.prepare_resumable_mode(entry, false)
    }

    pub fn prepare_resumable_one_shot(&self, entry: &str) -> Result<(), Error> {
        self.prepare_resumable_mode(entry, true)
    }

    fn prepare_resumable_mode(&self, entry: &str, one_shot: bool) -> Result<(), Error> {
        let &root = self
            .function_ids
            .get(entry)
            .ok_or_else(|| Error::InvalidPlan(format!("unknown entry {entry}")))?;
        self.functions[root]
            .compiled_graph
            .get_or_init(|| {
                let mut seen = vec![false; self.functions.len()];
                let mut pending = vec![root];
                seen[root] = true;
                while let Some(id) = pending.pop() {
                    let function = &self.functions[id];
                    function
                        .compiled
                        .get_or_init(|| {
                            if one_shot {
                                Body::compile_with_plan_one_shot(&function.function, function.vectors.as_deref())
                            } else {
                                Body::compile_with_plan(&function.function, function.vectors.as_deref())
                            }
                        })
                        .as_ref()
                        .map_err(|message| {
                            Error::InvalidPlan(format!(
                                "Cranelift compilation of {} failed: {message}",
                                function.function.name
                            ))
                        })?;
                    for target in function
                        .calls
                        .iter()
                        .flat_map(|block| block.iter().flatten())
                    {
                        if let CallTarget::Function(id) = target {
                            if !std::mem::replace(&mut seen[*id], true) {
                                pending.push(*id);
                            }
                        }
                    }
                }
                Ok(())
            })
            .clone()
    }

    #[cfg(test)]
    pub(super) fn run_resumable(
        &self,
        entry: &str,
        parameters: &[Value],
        options: Options,
    ) -> Outcome {
        self.run_resumable_inner(entry, parameters, options, false, Vec::new())
    }

    pub(super) fn run_resumable_with_native(
        &self,
        entry: &str,
        parameters: &[Value],
        options: Options,
    ) -> Outcome {
        self.run_resumable_inner(entry, parameters, options, true, Vec::new())
    }

    pub(super) fn run_resumable_with_prefix(
        &self,
        entry: &str,
        parameters: &[Value],
        options: Options,
        caller_frames: Vec<crate::owned_async::FrameLocation>,
    ) -> Outcome {
        let prefix = caller_frames;
        self.run_resumable_inner(entry, parameters, options, true, prefix)
    }

    fn run_resumable_inner(
        &self,
        entry: &str,
        parameters: &[Value],
        options: Options,
        allow_native_callees: bool,
        caller_prefix: Vec<crate::owned_async::FrameLocation>,
    ) -> Outcome {
        let mut runner = Runner {
            program: self,
            session: None,
            allow_native_callees,
            caller_prefix,
            options,
            frames: Vec::new(),
            prepaid: false,
            checks: CONTROL_INTERVAL,
            live_bytes: 0,
            retained: Vec::new(),
            retained_bytes: 0,
            output: Vec::new(),
            stats: Stats {
                backend: "cranelift-jit",
                jit_frames: "resumable",
                ..Stats::default()
            },
            spare: FrameBuffers::default(),
            exc_class: None,
            exc_reason: None,
            exc_trace: String::new(),
        };
        let result = self
            .prepare_resumable(entry)
            .and_then(|()| runner.execute_compiled(entry, parameters));
        let (reply, error) = match result {
            Ok(reply) => (reply, None),
            Err(error) => (None, Some(error)),
        };
        Outcome {
            reply,
            output: runner.output,
            stats: runner.stats,
            error,
        }
    }
}

impl Runner<'_> {
    pub(super) fn execute_compiled(
        &mut self,
        entry: &str,
        parameters: &[Value],
    ) -> Result<Option<Value>, Error> {
        self.start(entry, parameters, false)?;
        let mut host = CompiledHost {
            runner: self,
            pending: None,
        };
        loop {
            let frame = host
                .runner
                .frames
                .last()
                .ok_or_else(|| Error::InvalidPlan("missing JIT frame".into()))?;
            let body = frame
                .prepared
                .compiled
                .get()
                .and_then(|result| result.as_ref().ok())
                .ok_or_else(|| {
                    Error::InvalidPlan(format!(
                        "missing compiled body for {}",
                        frame.prepared.function.name
                    ))
                })?;
            let use_scalar =
                host.runner.session.is_none() || host.runner.frames.len() > 1;
            let has_scalar = use_scalar && body.scalar.is_some();
            if use_scalar {
                if let Some(kernel) = body.scalar.as_ref() {
                    let parent_depth = host.runner.frames.len().saturating_sub(1);
                    let ancestor_frames = host
                        .runner
                        .live_bytes
                        .saturating_sub(host.runner.frames.last().unwrap().bytes);
                    let scalar_ancestor = add(
                        add(ancestor_frames, host.runner.retained_bytes)?,
                        host.runner.output.len(),
                    )?;
                    let scalar_options = crate::owned_async::Options {
                        deadline: host.runner.options.deadline,
                        cancel: host.runner.options.cancel.clone(),
                        max_depth: host.runner.options.max_depth,
                        max_memory_bytes: host.runner.options.max_memory_bytes,
                        max_output_bytes: host.runner.options.max_output_bytes,
                        shared: None,
                        shared_output: None,
                    };
                    let mut scalar_stats = Stats::default();
                    let before_cursor;
                    let run_result = {
                        let frame = host.runner.frames.last_mut().unwrap();
                        before_cursor = frame.machine.cursor;
                        frame
                            .machine
                            .sync_scalar_budget(frame.slots.iter().map(|slot| slot.bytes));
                        kernel.run_sync(
                            &mut frame.machine,
                            &mut frame.scalar_validated,
                            &scalar_options,
                            scalar_ancestor,
                            parent_depth,
                            &mut scalar_stats,
                        )
                    };
                    host.runner.stats.fuel_used = host
                        .runner
                        .stats
                        .fuel_used
                        .saturating_add(scalar_stats.fuel_used);
                    host.runner.stats.steps = host
                        .runner
                        .stats
                        .steps
                        .saturating_add(scalar_stats.steps);
                    host.runner.stats.peak_memory_bytes = host
                        .runner
                        .stats
                        .peak_memory_bytes
                        .max(scalar_stats.peak_memory_bytes);
                    host.runner.stats.max_depth = host
                        .runner
                        .stats
                        .max_depth
                        .max(scalar_stats.max_depth);
                    let progressed = {
                        let frame = host.runner.frames.last().unwrap();
                        frame.machine.cursor != before_cursor
                            || scalar_stats.fuel_used != 0
                            || scalar_stats.steps != 0
                    };
                    if progressed {
                        sync_frame_after_scalar(host.runner, ancestor_frames)?;
                    }
                    if let Err(err) = run_result {
                        let mapped = map_scalar_error(err);
                        if host.runner.try_catch_error(&mapped)? {
                            continue;
                        }
                        return Err(mapped);
                    }
                }
            }
            if let Some(frame) = host.runner.frames.last_mut() {
                frame.scalar_validated = None;
            }
            let mut budget = u32::MAX;
            let stop_res = if has_scalar {
                body.run_scalar_fallback(&mut host, &mut budget)
            } else {
                body.run(&mut host, &mut budget)
            };
            let stop = match stop_res {
                Ok(s) => s,
                Err(err) => {
                    host.pending = None;
                    let err = Error::from(err);
                    if host.runner.try_catch_error(&err)? {
                        continue;
                    }
                    return Err(err);
                }
            };
            match stop {
                Stop::Switched | Stop::Yielded => continue,
                Stop::Await => return Err(Error::Runtime(Fault::InvalidPlan("inline await outside async frame".into()))),
                Stop::Complete(result) => {
                    host.runner.control()?;
                    return Ok(result.reply);
                }
            }
        }
    }
}

struct CompiledHost<'r, 'p> {
    runner: &'r mut Runner<'p>,
    // The native body advances its cursor before the post-operation accounting.
    pending: Option<(Cursor, Option<Reg>)>,
}

impl CompiledHost<'_, '_> {
    fn before_step(&mut self, op: Option<&Op>) -> Result<(), Error> {
        let runner = &mut *self.runner;
        runner.tick()?;
        let frame = runner.frames.last().unwrap();
        let cursor = frame.machine.cursor;
        let prepared = frame.prepared;
        let block = &prepared.function.blocks[cursor.block];
        let mut consumed = None;
        if let Some(op) = op {
            if matches!(op, Op::Call { .. } | Op::CallUnit { .. }) {
                // call() reserves the copies, output or callee frame before performing any work.
                return Ok(());
            }
            let moving = prepared.vectors.as_ref().is_some_and(|plan| {
                plan.moves_push_source(cursor.block, cursor.next_op)
                    || plan.moves_update_source(cursor.block, cursor.next_op)
            });
            consumed = moving.then(|| updated_source(op)).flatten();
            if let Some(source) = consumed {
                runner.preflight_update(op, source)?;
            } else {
                runner.preflight(runner.operation_inputs(op)?, runner.growth(op)?)?;
            }
        } else if !cursor.entered {
            if let Some(edge) = cursor
                .predecessor
                .and_then(|from| prepared.vectors.as_ref()?.phi_edge(cursor.block, from))
            {
                runner.preflight_vector_edge(edge)?;
            } else {
                let mut inputs = Metric::default();
                let mut count = 0;
                for op in &block.operations {
                    let Op::Phi { sources, .. } = op else {
                        break;
                    };
                    let source = sources
                        .iter()
                        .find(|(pred, _)| Some(pred.0) == cursor.predecessor)
                        .ok_or_else(|| Error::InvalidPlan("missing Phi predecessor".into()))?
                        .1;
                    let cost = frame.get(source)?;
                    inputs.bytes = add(inputs.bytes, cost.bytes)?;
                    inputs.work = work_add(inputs.work, cost.work)?;
                    count += 1;
                }
                runner.preflight(inputs, mul(count, size_of::<Value>())?)?;
            }
        } else {
            let input = match block.exit.as_ref() {
                Some(Exit::Branch { condition, .. }) => Some(*condition),
                Some(Exit::Return(_) | Exit::ReturnUnit) => return Ok(()),
                _ => None,
            };
            runner.preflight_exit(input, false, cursor.block)?;
        }
        runner.stats.steps = runner.stats.steps.saturating_add(1);
        self.pending = Some((cursor, consumed));
        Ok(())
    }

    fn after_step(&mut self) -> Result<(), Error> {
        let Some((cursor, consumed)) = self.pending.take() else {
            return Ok(());
        };
        let runner = &mut *self.runner;
        let frame = runner.frames.last_mut().unwrap();
        let prepared = frame.prepared;
        let block = &prepared.function.blocks[cursor.block];
        if cursor.entered {
            if let Some(op) = block.operations.get(cursor.next_op) {
                runner.settle(consumed, nested::defined_register_iter(op))?;
            }
            return Ok(());
        }
        // Phi moves and all destinations belong to one parallel assignment. Release
        // the old source metrics first, including a source redefined by another Phi.
        let before = frame.bytes;
        if let Some(edge) = cursor
            .predecessor
            .and_then(|from| prepared.vectors.as_ref()?.phi_edge(cursor.block, from))
        {
            for phi in &edge.assignments {
                if phi.source != phi.dest && matches!(phi.transfer, Transfer::Move) {
                    frame.release(phi.source);
                }
            }
        }
        frame.refresh(block.operations.iter().map_while(|op| match op {
            Op::Phi { dest, .. } => Some(*dest),
            _ => None,
        }))?;
        runner.live_bytes = add(runner.live_bytes - before, frame.bytes)?;
        runner.memory(0)
    }

    fn complete_frame(&mut self, reply: Option<Reg>) -> Result<Option<Completed>, Error> {
        let runner = &mut *self.runner;
        let frame = runner.frames.last().unwrap();
        if runner.prepaid && runner.frames.len() == 1 {
            if let Some(reg) = reply {
                let shape = &frame.prepared.function.kinds[reg.0];
                if !fixed_scalar(shape) && *shape != ValueShape::Atom {
                    let work = frame.get(reg)?.work;
                    runner.charge(work)?;
                }
            }
        }
        let frame = runner.frames.last().unwrap();
        runner.preflight_exit(reply, true, frame.machine.cursor.block)?;
        runner.stats.steps = runner.stats.steps.saturating_add(1);
        let reply = reply
            .map(|reg| runner.frames.last_mut().unwrap().machine.take_return(reg))
            .transpose()?;
        Ok(runner.finish(reply)?.map(|reply| Completed {
            reply,
            state: Vec::new(),
        }))
    }

    fn try_call_native(
        &mut self,
        index: usize,
        args: &[Reg],
        dest: Option<Reg>,
    ) -> Result<Option<u32>, Fault> {
        if self.runner.session.is_some() {
            let callee = &self.runner.program.functions[index];
            let has_compiled_jit = callee
                .compiled
                .get()
                .and_then(|res| res.as_ref().ok())
                .is_some_and(|body| body.has_jit());
            if !has_compiled_jit {
                let calls_fn = callee
                    .calls
                    .iter()
                    .flat_map(|b| b.iter().flatten())
                    .any(|t| matches!(t, CallTarget::Function(_)));
                if !calls_fn {
                    return Ok(None);
                }
            }
        }
        let callee_name = self.runner.program.functions[index].function.name.as_str();
        let Ok(compiled) = self.runner.program.cranelift_program(callee_name) else {
            return Ok(None);
        };
        self.runner.control().map_err(as_fault)?;
        let base_depth = self.runner.frames.len();
        if base_depth >= self.runner.options.max_depth {
            return Err(as_fault(Error::DepthExceeded));
        }
        let avail_depth = self.runner.options.max_depth - base_depth;
        let base_mem = add(
            add(self.runner.live_bytes, self.runner.retained_bytes).map_err(as_fault)?,
            self.runner.output.len(),
        )
        .map_err(as_fault)?;
        let Some(avail_mem) = self.runner.options.max_memory_bytes.checked_sub(base_mem) else {
            return Err(as_fault(Error::MemoryExceeded));
        };
        let Some(avail_output) = self
            .runner
            .options
            .max_output_bytes
            .checked_sub(self.runner.output.len())
        else {
            return Err(as_fault(Error::OutputExceeded));
        };
        let caller = self.runner.frames.last().unwrap();
        let mut arg_vals = Vec::with_capacity(args.len());
        for &arg in args {
            arg_vals.push(caller.read_value(arg).map_err(as_fault)?);
        }
        let callee_options = Options {
            max_depth: avail_depth,
            max_memory_bytes: avail_mem,
            max_output_bytes: avail_output,
            cancel: self.runner.options.cancel.clone(),
            deadline: self.runner.options.deadline,
        };
        let mut stackless = false;
        let Some(outcome) = compiled.run_with_hosts(
            callee_name,
            &arg_vals,
            &callee_options,
            None,
            Some(self.runner.program),
            true,
            None,
            || {
                stackless = true;
                Outcome {
                    reply: None,
                    output: Vec::new(),
                    stats: Stats::default(),
                    error: None,
                }
            },
        ) else {
            return Ok(None);
        };
        if stackless {
            return Ok(None);
        }
        if !outcome.output.is_empty() {
            let needed = add(self.runner.output.len(), outcome.output.len()).map_err(as_fault)?;
            if needed > self.runner.options.max_output_bytes {
                return Err(as_fault(Error::OutputExceeded));
            }
            self.runner.memory(outcome.output.len()).map_err(as_fault)?;
            self.runner
                .output
                .try_reserve_exact(outcome.output.len())
                .map_err(|_| as_fault(Error::MemoryExceeded))?;
            self.runner.output.extend_from_slice(&outcome.output);
        }
        let used = outcome.stats.fuel_used;
        self.runner.stats.fuel_used = self.runner.stats.fuel_used.saturating_add(used);
        self.runner.stats.steps = self
            .runner
            .stats
            .steps
            .saturating_add(outcome.stats.steps.max(1));
        self.runner.stats.max_depth = self
            .runner
            .stats
            .max_depth
            .max(base_depth.saturating_add(outcome.stats.max_depth));
        self.runner.stats.peak_memory_bytes = self
            .runner
            .stats
            .peak_memory_bytes
            .max(base_mem.saturating_add(outcome.stats.peak_memory_bytes));
        if self.runner.stats.jit_frames == "resumable" {
            self.runner.stats.jit_frames = "mixed";
        }
        if let Some(error) = outcome.error {
            return Err(as_fault(error));
        }
        match (dest, outcome.reply) {
            (Some(reg), Some(val)) => {
                self.runner
                    .frames
                    .last_mut()
                    .unwrap()
                    .machine
                    .write(reg, val)?;
            }
            (None, None) => {}
            _ => return Err(Fault::InvalidPlan("JIT callee return mismatch".into())),
        }
        self.runner
            .frames
            .last_mut()
            .unwrap()
            .machine
            .cursor
            .next_op += 1;
        self.runner.refresh(dest).map_err(as_fault)?;
        Ok(Some(0))
    }
}

fn sync_frame_after_scalar(runner: &mut Runner<'_>, ancestor: usize) -> Result<(), Error> {
    let frame = runner.frames.last_mut().unwrap();
    let base = Frame::storage(&frame.prepared.function)?;
    let mut bytes = base;
    let costs_len = frame
        .machine
        .scalar_budget_costs()
        .map_or(0, <[usize]>::len);
    for idx in 0..frame.slots.len() {
        let new_cost = if idx < costs_len {
            frame.machine.scalar_budget_costs().unwrap()[idx]
        } else {
            0
        };
        if frame.machine.registers[idx].is_none() {
            frame.slots[idx] = RegisterSlot::default();
            continue;
        }
        let shape = &frame.prepared.function.kinds[idx];
        let old = frame.slots[idx];
        if new_cost != 0 && old.bytes == new_cost && matches!(shape, ValueShape::Bool | ValueShape::Char | ValueShape::U64 | ValueShape::I64) {
            bytes = add(bytes, old.bytes.saturating_sub(size_of::<Value>()))?;
            continue;
        }
        let metric = typed_metric(
            frame.machine.registers[idx].as_ref().unwrap(),
            shape,
        )?;
        frame.slots[idx] = RegisterSlot {
            bytes: metric.bytes,
            word: metric.work,
        };
        bytes = add(bytes, metric.bytes.saturating_sub(size_of::<Value>()))?;
    }
    frame.bytes = bytes;
    runner.live_bytes = add(ancestor, bytes)?;
    let total = add(add(runner.live_bytes, runner.retained_bytes)?, runner.output.len())?;
    runner.stats.peak_memory_bytes = runner.stats.peak_memory_bytes.max(total);
    Ok(())
}

fn map_scalar_error(error: crate::owned_async::Error) -> Error {
    match error {
        crate::owned_async::Error::Plan(msg) => Error::InvalidPlan(msg),
        crate::owned_async::Error::Machine(fault) => Error::from(fault),
        crate::owned_async::Error::Cancelled => Error::Cancelled,
        crate::owned_async::Error::DeadlineExceeded => Error::DeadlineExceeded,
        crate::owned_async::Error::DepthExceeded => Error::DepthExceeded,
        crate::owned_async::Error::MemoryExceeded => Error::MemoryExceeded,
        crate::owned_async::Error::OutputExceeded => Error::OutputExceeded,
        crate::owned_async::Error::ReplyType(msg) => Error::InvalidValue(msg),
        other => Error::InvalidPlan(format!("unexpected scalar kernel error: {other:?}")),
    }
}

fn as_fault(error: Error) -> Fault {
    match error {
        Error::Runtime(fault) => fault,
        Error::InvalidPlan(message) => Fault::InvalidPlan(message),
        Error::InvalidValue(message) => Fault::InvalidValue(message),
        Error::DepthExceeded => Fault::DepthExceeded,
        Error::MemoryExceeded => Fault::MemoryExceeded,
        Error::OutputExceeded => Fault::OutputExceeded,
        Error::Cancelled => Fault::Cancelled,
        Error::DeadlineExceeded => Fault::DeadlineExceeded,
        Error::ShutdownTimeout => Fault::InvalidPlan(error.to_string()),
    }
}

impl Host for CompiledHost<'_, '_> {
    fn machine(&mut self) -> &mut Machine {
        &mut self.runner.frames.last_mut().unwrap().machine
    }
    fn before(&mut self, op: Option<&Op>, reduction: Option<crate::jit_fuel::Reduction>) -> Result<u32, Fault> {
        // A Shell root also takes snapshots of its retained bindings.
        let reduction = reduction.filter(|_| self.runner.session.is_none() || self.runner.frames.len() > 1);
        self.runner.prepaid = reduction.is_some_and(|r| r.extra == crate::jit_fuel::ExtraCost::None);
        if let Some(cost) = reduction.map(|r| r.base).filter(|&c| c != 0) {
            self.runner.charge(cost).map_err(as_fault)?;
        }
        self.before_step(op).map_err(as_fault)?;
        Ok(0)
    }
    fn after(&mut self) -> Result<(), Fault> {
        self.after_step().map_err(as_fault)
    }
    fn call(&mut self, _name: &str, args: &[Reg], dest: Option<Reg>, _budget: u32) -> Result<Option<u32>, Fault> {
        let frame = self.runner.frames.last().unwrap();
        let cursor = frame.machine.cursor;
        let target =
            frame.prepared.calls[cursor.block][cursor.next_op].expect("verified call target");
        if self.runner.allow_native_callees {
            if let CallTarget::Function(index) = target {
                if let Some(result) = self.try_call_native(index, args, dest)? {
                    return Ok(Some(result));
                }
            }
        }
        self.runner.call(target, args, dest).map_err(as_fault)?;
        Ok(None)
    }
    fn returning(
        &mut self,
        reply: Option<Reg>,
        captures: Option<&[Reg]>,
    ) -> Result<Option<Completed>, Fault> {
        if captures.is_some() {
            return Err(Fault::InvalidPlan(
                "Actor capture in ordinary JIT function".into(),
            ));
        }
        self.complete_frame(reply).map_err(as_fault)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn branching_subtrees_preserve_depth_limits_and_exact_reductions() {
        let source = "fork(n:u64):u64 ->
            if n<2 -> begin return n end end, return fork(n-1)+fork(n-2) .";
        let program = Program::new(nested::lower(&celc_parser::parse(source).unwrap()).unwrap()).unwrap();
        for (n, answer) in [(0, 0), (2, 1), (9, 34), (17, 1597)] {
            let args = [Value::U64(n)];
            let ok = program.run("fork", &args, Options::default());
            assert_eq!(ok.reply, Some(Value::U64(answer)));
            assert_eq!(ok.stats.jit_frames, "native-stack");
            // At these depths the recursion peak exceeds host argument staging.
            if n >= 9 {
                let peak = ok.stats.peak_memory_bytes;
                for (limit, error) in [(peak, None), (peak - 1, Some(Error::MemoryExceeded))] {
                    let run = program.run("fork", &args, Options { max_memory_bytes: limit, ..Default::default() });
                    assert_eq!(run.error, error, "n={n}, memory={limit}");
                }
            }
            for depth in [1, n.max(1) as usize, 30] {
                let opts = Options { max_depth: depth, ..Default::default() };
                let a = program.run("fork", &args, opts.clone());
                let b = program.run_resumable("fork", &args, opts);
                assert_eq!((a.reply, a.error, a.stats.fuel_used), (b.reply, b.error, b.stats.fuel_used),
                           "n={n}, depth={depth}");
            }
        }
    }

    #[test]
    fn reverse_scan_preserves_bounds_comparison_and_fuel_across_refills() {
        let source = "scan(xs:Vec<i64>,p:u64,key:i64):u64 ->
               while p>0 andalso xs[p-1]>=key {p-=1}, return p.
            control(xs:Vec<i64>,p:u64,key:i64):u64 ->
               while p>0 andalso key<=xs[p-1] {p-=1}, return p.";
        let program = Program::new(nested::lower(&celc_parser::parse(source).unwrap()).unwrap()).unwrap();
        let n = 20_000;
        let xs = Value::Vector { elements: (0..n).map(|i| Value::I64(i as i64 - 10_000)).collect(), capacity: n };
        for (pos, key, expected) in [(0,-12,Some(0)), (100,-9_909,Some(91)),
                                     (20_000,-10_001,Some(0)), (20_001,0,None)] {
            let args = [xs.clone(), Value::U64(pos), Value::I64(key)];
            let control = program.run("control", &args, Options::default());
            assert_eq!(control.reply, expected.map(Value::U64));
            assert_eq!(control.error.is_none(), expected.is_some());
            let a = program.run("scan", &args, Options::default());
            let b = program.run("control", &args, Options::default());
            assert_eq!(a.stats.jit_frames, "native-stack");
            assert_eq!((a.reply,a.error,a.stats.fuel_used,a.stats.peak_memory_bytes),
                       (b.reply,b.error,b.stats.fuel_used,b.stats.peak_memory_bytes), "pos={pos}");
        }
    }

    #[test]
    fn ordinary_fuel_matches_for_real_heap_and_native_frames() {
        let source = "sum(n:u64):u64 -> if n==0 -> begin return 0 end end, return n+sum(n-1) .
            loop_sum(n:u64):u64 -> i:u64=0, a:u64=0, while i<n { a+=i, i+=1 }, return a.";
        let program = Program::new(nested::lower(&celc_parser::parse(source).unwrap()).unwrap()).unwrap();
        for name in ["sum", "loop_sum"] {
            program.prepare_jit(name).unwrap();
            let args = [Value::U64(64)];
            let opts = Options { max_depth: 1_000_000, ..Default::default() };
            let native = program.run(name, &args, opts.clone());
            let heap = program.run_resumable(name, &args, opts.clone());
            assert_eq!((native.stats.jit_frames, heap.stats.jit_frames), ("native-stack", "resumable"));
            assert_eq!(native.error, None);
            assert_eq!(native.reply, heap.reply);
            assert_eq!(native.stats.fuel_used, heap.stats.fuel_used);
            let exact = native.stats.fuel_used;
            if name == "sum" { assert_eq!(exact, 4 + 65); }
        }
    }

    #[test]
    fn loops_only_share_a_reduction_with_an_unconditional_guest_call() {
        let source = r#"
            step(i:u64):u64 -> return i+1 .
            covered(n:u64):u64 -> i:u64=0, while i<n { i=step(i) }, return i .
            optional(n:u64,call:bool):u64 ->
                i:u64=0, while i<n {
                    if call -> begin i=step(i) end; _ -> begin i+=1 end end
                }, return i
            .
        "#;
        let program = Program::new(nested::lower(&celc_parser::parse(source).unwrap()).unwrap()).unwrap();
        for (entry, flag, reductions) in [("covered", None, 1), ("optional", Some(false), 1),
                                         ("optional", Some(true), 2)] {
            let run = |n, resumable| {
                let mut args = vec![Value::U64(n)];
                args.extend(flag.map(Value::Bool));
                let options = Options::default();
                if resumable { program.run_resumable(entry, &args, options) }
                else { program.run(entry, &args, options) }
            };
            for resumable in [false, true] {
                let base = run(0, resumable);
                assert_eq!(base.error, None);
                let n = 37;
                let exact = base.stats.fuel_used + n * reductions;
                let ok = run(n, resumable);
                assert_eq!(ok.reply, Some(Value::U64(n)), "{entry}/{flag:?}: {:?}", ok.error);
                assert_eq!(ok.stats.fuel_used, exact);
                assert_eq!(ok.stats.jit_frames, if resumable { "resumable" } else { "native-stack" });
            }
        }
    }

    #[test]
    fn value_calls_and_host_aggregate_results_pay_for_the_actual_input() {
        let source = "hex(b:Binary):String -> return std::binary::hex_encode(b).
             size(b:Binary):u64 -> return len(b).
             echo(xs:Vec<u64>):Vec<u64> -> return xs.
             pass(xs:Vec<u64>):Vec<u64> -> return echo(xs).";
        let program = Program::new(nested::lower(&celc_parser::parse(source).unwrap()).unwrap()).unwrap();
        for n in [0, 257] {
            for (name, arg) in [("hex", Value::Bytes(vec![3; n].into())), ("size", Value::Bytes(vec![3; n].into())),
                ("echo", Value::Vector{elements:vec![Value::U64(2);n].into(),capacity:n}),
                ("pass", Value::Vector{elements:vec![Value::U64(2);n].into(),capacity:n})] {
                let args = [arg];
                let native = program.run(name, &args, Options::default());
                assert_eq!(native.error,None,"{name}");
                let exact = native.stats.fuel_used;
                if name == "pass" {
                    // Calling echo adds one function entry even for large Vecs.
                    let direct = program.run("echo", &args, Options::default());
                    assert_eq!(exact, direct.stats.fuel_used + 1);
                }
                let a = program.run(name,&args,Options::default());
                let b = program.run_resumable(name,&args,Options::default());
                assert_eq!((a.reply,&a.error,a.stats.fuel_used),(b.reply,&b.error,b.stats.fuel_used),"{name}/{n}");
            }
        }
    }

    #[test]
    fn collection_work_does_not_change_the_price_of_an_ordinary_call() {
        let source = "sum(n:u64):u64 -> if n==0 -> begin return 0 end end, return n+sum(n-1).
            mixed(n:u64):u64 -> xs:Vec<u64>=vec_new(),vec_push(xs,7),return len(xs)+sum(n).";
        let program = Program::new(nested::lower(&celc_parser::parse(source).unwrap()).unwrap()).unwrap();
        for name in ["sum", "mixed"] { program.prepare_jit(name).unwrap(); }
        let delta = |name: &str, heap: bool| {
            let run = |n| {
                let args = [Value::U64(n)];
                let out = if heap { program.run_resumable(name, &args, Options::default()) }
                    else { program.run(name, &args, Options::default()) };
                assert_eq!(out.error, None);
                assert_eq!(out.reply, Some(Value::U64(n*(n+1)/2 + u64::from(name=="mixed"))));
                out.stats.fuel_used
            };
            run(64) - run(0)
        };
        let expected = delta("sum", false);
        for heap in [true, false] { assert_eq!(delta("mixed", heap), expected); }
    }

    #[test]
    fn slice_with_index_runs_on_native_stack_and_matches_resumable() {
        let source = r#"
            main(): i64 ->
                xs = [1, 2, 3, 4],
                view = xs[1..3],
                alias = view,
                view[0] = 11,
                return view[0] + alias[0] + xs[1]
            .
        "#;
        let program = Program::new(nested::lower(&celc_parser::parse(source).unwrap()).unwrap()).unwrap();
        let native = program.run("main", &[], Options::default());
        let heap = program.run_resumable("main", &[], Options::default());
        assert_eq!(native.error, None);
        assert_eq!(native.stats.jit_frames, "native-stack");
        assert_eq!(native.reply, Some(Value::I64(11 + 2 + 2)));
        assert_eq!((native.reply, native.error), (heap.reply, heap.error));
    }

    #[test]
    fn session_program_dispatches_eligible_helper_to_native_stack() {
        let source = r#"
            sum(n: u64): u64 ->
                i: u64 = 0,
                acc: u64 = 0,
                while i < n {
                    acc = acc + i,
                    i = i + 1
                },
                return acc
            .
            main(): u64 ->
                x: u64 = sum(200),
                return x
            .
        "#;
        let funcs = nested::lower(&celc_parser::parse(source).unwrap()).unwrap();
        let main_fn = funcs.iter().find(|f| f.name == "main").unwrap();
        let ret_reg = main_fn
            .blocks
            .iter()
            .enumerate()
            .find_map(|(b, blk)| match blk.exit {
                Some(Exit::Return(reg)) => Some((b, reg)),
                _ => None,
            })
            .unwrap();
        let plan = nested::session::Plan {
            functions: funcs,
            entry: "main".into(),
            bindings: vec![ValueShape::U64],
            returns: vec![nested::session::ReturnSite {
                block: nested::Block(ret_reg.0),
                values: vec![ret_reg.1],
            }],
        };
        let session = SessionProgram::new(plan).unwrap();
        let out = session.run(&[], Options::default());
        assert_eq!(out.outcome.error, None);
        assert_eq!(out.outcome.reply, Some(Value::U64(19900)));
        assert_eq!(out.bindings, vec![Value::U64(19900)]);
        assert_eq!(out.outcome.stats.jit_frames, "mixed");
    }

    #[test]
    fn resumable_caller_dispatches_eligible_callee_to_native_stack() {
        let source = r#"
            work(n: u64): u64 ->
                i: u64 = 0,
                acc: u64 = 0,
                while i < n {
                    acc = acc + i,
                    i = i + 1
                },
                print_u64(acc),
                return acc
            .
            recurse(n: u64): u64 ->
                if n == 0 -> begin return 0 end end,
                return 1 + recurse(n - 1)
            .
            entry(n: u64): u64 ->
                trace: String = std::debug::stacktrace(),
                return work(n) + len(trace) - len(trace)
            .
            entry_depth(n: u64): u64 ->
                trace: String = std::debug::stacktrace(),
                return recurse(n) + len(trace) - len(trace)
            .
        "#;
        let program = Program::new(nested::lower(&celc_parser::parse(source).unwrap()).unwrap()).unwrap();
        let mixed = program.run("entry", &[Value::U64(100)], Options::default());
        let heap = program.run_resumable("entry", &[Value::U64(100)], Options::default());
        assert_eq!(mixed.error, None);
        assert_eq!(mixed.stats.jit_frames, "mixed");
        assert_eq!(heap.stats.jit_frames, "resumable");
        assert_eq!(mixed.reply, Some(Value::U64(4950)));
        assert_eq!((mixed.reply, &mixed.output), (heap.reply, &heap.output));

        // Depth limit propagation from resumable caller into native-stack callee.
        let tight_depth = Options { max_depth: 5, ..Options::default() };
        let d_mixed = program.run("entry_depth", &[Value::U64(10)], tight_depth.clone());
        let d_heap = program.run_resumable("entry_depth", &[Value::U64(10)], tight_depth);
        assert_eq!(d_mixed.error, Some(Error::DepthExceeded));
        assert_eq!(d_mixed.error, d_heap.error);

    }

    #[test]
    fn native_caller_bridges_ineligible_callee_and_keeps_hot_path_native() {
        let source = r#"
            cold_helper(x: u64): u64 ->
                trace: String = std::debug::stacktrace(),
                print_u64(x),
                return x + len(trace) - len(trace) + 7
            .
            hot_entry(trigger: bool, n: u64): u64 ->
                i: u64 = 0,
                acc: u64 = 0,
                while i < n {
                    acc = acc + i,
                    i = i + 1
                },
                if trigger -> begin
                    return cold_helper(acc)
                end end,
                return acc
            .
        "#;
        let program = Program::new(nested::lower(&celc_parser::parse(source).unwrap()).unwrap()).unwrap();

        // Hot path does not touch the bridged callee: stays pure native-stack.
        let hot = program.run("hot_entry", &[Value::Bool(false), Value::U64(100)], Options::default());
        let hot_oracle = program.run_resumable("hot_entry", &[Value::Bool(false), Value::U64(100)], Options::default());
        assert_eq!(hot.error, None);
        assert_eq!(hot.stats.jit_frames, "native-stack");
        assert_eq!(hot.reply, Some(Value::U64(4950)));
        assert_eq!((hot.reply, &hot.output), (hot_oracle.reply, &hot_oracle.output));

        // Cold branch triggers Native -> Resumable bridge: reports mixed and matches oracle.
        let cold = program.run("hot_entry", &[Value::Bool(true), Value::U64(100)], Options::default());
        let cold_oracle = program.run_resumable("hot_entry", &[Value::Bool(true), Value::U64(100)], Options::default());
        assert_eq!(cold.error, None);
        assert_eq!(cold.stats.jit_frames, "mixed");
        assert_eq!(cold.reply, Some(Value::U64(4957)));
        assert!(cold.stats.max_depth >= 2);
        assert_eq!((cold.reply, &cold.output), (cold_oracle.reply, &cold_oracle.output));

        // Depth limit propagation across Native -> Resumable bridge.
        let tight_depth = Options { max_depth: 1, ..Options::default() };
        let d_out = program.run("hot_entry", &[Value::Bool(true), Value::U64(5)], tight_depth.clone());
        let d_oracle = program.run_resumable("hot_entry", &[Value::Bool(true), Value::U64(5)], tight_depth);
        assert_eq!(d_out.error, Some(Error::DepthExceeded));
        assert_eq!(d_out.error, d_oracle.error);

        // Output limit propagation across Native -> Resumable bridge.
        let tight_out = Options { max_output_bytes: 2, ..Options::default() };
        let o_out = program.run("hot_entry", &[Value::Bool(true), Value::U64(100)], tight_out.clone());
        let o_oracle = program.run_resumable("hot_entry", &[Value::Bool(true), Value::U64(100)], tight_out);
        assert_eq!(o_out.error, Some(Error::OutputExceeded));
        assert_eq!(o_out.error, o_oracle.error);
    }

    #[test]
    fn native_to_resumable_to_native_roundtrip_matches_oracle() {
        let source = r#"
            native_leaf(n: u64): u64 ->
                i: u64 = 0,
                acc: u64 = 0,
                while i < n {
                    acc = acc + i,
                    i = i + 1
                },
                return acc
            .
            resumable_mid(n: u64): u64 ->
                trace: String = std::debug::stacktrace(),
                v: u64 = native_leaf(n),
                print_u64(v),
                return v + len(trace) - len(trace) + 1
            .
            native_root(n: u64): u64 ->
                return resumable_mid(n) * 2
            .
        "#;
        let program = Program::new(nested::lower(&celc_parser::parse(source).unwrap()).unwrap()).unwrap();
        let out = program.run("native_root", &[Value::U64(100)], Options::default());
        let oracle = program.run_resumable("native_root", &[Value::U64(100)], Options::default());
        assert_eq!(out.error, None);
        assert_eq!(out.stats.jit_frames, "mixed");
        assert_eq!(out.reply, Some(Value::U64(9902)));
        assert!(out.stats.max_depth >= 3);
        assert_eq!((out.reply, &out.output), (oracle.reply, &oracle.output));
    }

    #[test]
    fn sync_resumable_uses_scalar_kernel_for_hot_loop_and_matches_mir() {
        let source = r#"
            resumable_hot(n: u64): u64 ->
                trace: String = std::debug::stacktrace(),
                data: [u64; 4] = [3, 5, 7, 11],
                i: u64 = 0,
                acc: u64 = 0,
                while i < n {
                    acc = acc + data[i % 4] + i,
                    i = i + 1
                },
                return acc + len(trace) - len(trace)
            .
        "#;
        let program = Program::new(nested::lower(&celc_parser::parse(source).unwrap()).unwrap()).unwrap();
        let out = program.run("resumable_hot", &[Value::U64(10_000)], Options::default());
        assert_eq!(out.error, None);
        assert_eq!(out.stats.jit_frames, "resumable");
        // Confirm the resumable body actually built and armed its scalar loop kernel.
        let body = program.functions
            .iter()
            .find(|f| f.function.name == "resumable_hot")
            .unwrap()
            .compiled
            .get()
            .and_then(|res| res.as_ref().ok())
            .expect("compiled resumable body");
        assert!(body.has_scalar_kernel(), "sync resumable body must build scalar kernel");

        // Compare against pure MIR / bytecode oracle via run_with_engine or analytical value:
        // sum_{i=0..9999} i = 49_995_000; 2500 * (3+5+7+11) = 65_000 => 50_060_000.
        assert_eq!(out.reply, Some(Value::U64(50_060_000)));
        assert!(out.stats.fuel_used > 0);
        assert!(out.stats.steps > 0);

        // Cancellation flag must stop cleanly with Cancelled.
        let flag = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let cancel_opts = Options { cancel: Some(flag), ..Options::default() };
        let cancel_out = program.run_resumable("resumable_hot", &[Value::U64(10_000)], cancel_opts);
        assert_eq!(cancel_out.error, Some(Error::Cancelled));
    }

    #[test]
    fn sync_resumable_scalar_kernel_preserves_arithmetic_faults() {
        let source = r#"
            resumable_fault(n: u64): u64 ->
                trace: String = std::debug::stacktrace(),
                i: u64 = 0,
                acc: u64 = 0,
                while i < n {
                    d: u64 = n - 1 - i,
                    acc = acc + (100 / d),
                    i = i + 1
                },
                return acc + len(trace) - len(trace)
            .
        "#;
        let program = Program::new(nested::lower(&celc_parser::parse(source).unwrap()).unwrap()).unwrap();
        let out = program.run("resumable_fault", &[Value::U64(20)], Options::default());
        assert_eq!(out.error, Some(Error::Runtime(Fault::Arithmetic)));
        let oracle = program.run_resumable("resumable_fault", &[Value::U64(20)], Options::default());
        assert_eq!(out.error, oracle.error);
    }

    #[test]
    fn mixed_jit_bridge_preserves_outer_native_stacktrace_frames() {
        let source = r#"
            cold_leaf(x: u64): String ->
                trace: String = std::debug::stacktrace(),
                if x == 0 -> begin
                    return trace
                end end,
                return trace
            .
            native_mid(x: u64): String ->
                return cold_leaf(x + 1)
            .
            main(x: u64): String ->
                return native_mid(x + 1)
            .
        "#;
        let program = Program::new(nested::lower(&celc_parser::parse(source).unwrap()).unwrap()).unwrap();
        let out = program.run("main", &[Value::U64(1)], Options::default());
        let oracle = program.run_resumable("main", &[Value::U64(1)], Options::default());
        assert_eq!(out.error, None);
        assert_eq!(oracle.error, None);
        assert_eq!(out.stats.max_depth, 3);
        let Some(Value::Text(trace)) = out.reply else { panic!("expected String trace") };
        let Some(Value::Text(oracle_trace)) = oracle.reply else { panic!("expected oracle String trace") };
        assert!(trace.contains("main"), "mixed JIT trace missing outer main: {trace}");
        assert!(trace.contains("native_mid"), "mixed JIT trace missing native_mid: {trace}");
        assert!(trace.contains("cold_leaf"), "mixed JIT trace missing cold_leaf: {trace}");
        assert_eq!(trace, oracle_trace);
    }

    #[test]
    fn sync_resumable_scalar_kernel_accounts_for_buffered_output_memory() {
        let source = r#"
            resumable_with_output(n: u64): u64 ->
                trace: String = std::debug::stacktrace(),
                i: u64 = 0,
                while i < 64 {
                    print("0123456789abcdef"),
                    i = i + 1
                },
                v: Vec<u64> = vec_new(),
                j: u64 = 0,
                while j < n {
                    vec_push(v, j),
                    j = j + 1
                },
                return len(v) + len(trace) - len(trace)
            .
        "#;
        let program = Program::new(nested::lower(&celc_parser::parse(source).unwrap()).unwrap()).unwrap();
        let baseline = program.run("resumable_with_output", &[Value::U64(128)], Options::default());
        assert_eq!(baseline.error, None);
        assert!(baseline.output.len() >= 1024);
        assert!(baseline.stats.peak_memory_bytes >= baseline.output.len() + 1024);
        // Tight memory limit below (live vector + frame + buffered output) must fail with MemoryExceeded.
        let tight = Options {
            max_memory_bytes: baseline.output.len() + 512,
            ..Options::default()
        };
        let out = program.run("resumable_with_output", &[Value::U64(128)], tight);
        assert_eq!(out.error, Some(Error::MemoryExceeded));
    }

    #[test]
    fn cross_backend_parity_return_error_output_and_stacktrace() {
        let engines = [
            crate::eval::Engine::Mir,
            crate::eval::Engine::Bytecode,
            crate::eval::Engine::BytecodeStack,
            crate::eval::Engine::CraneliftJit,
            crate::eval::Engine::Tiered,
        ];
        let assert_all_match = |source: &str, entry: &str, args: &[Value], opts: Options| {
            let program = Program::new(nested::lower(&celc_parser::parse(source).unwrap()).unwrap()).unwrap();
            let baseline = program.run_with_engine(entry, args, opts.clone(), crate::eval::Engine::Mir);
            for engine in &engines[1..] {
                let got = program.run_with_engine(entry, args, opts.clone(), *engine);
                assert_eq!(got.reply, baseline.reply, "reply mismatch on {engine:?} for {entry}");
                assert_eq!(got.error.as_ref().map(Error::code), baseline.error.as_ref().map(Error::code), "error code mismatch on {engine:?} for {entry}: got={:?} baseline={:?}", got.error, baseline.error);
                assert_eq!(got.output, baseline.output, "output mismatch on {engine:?} for {entry}");
            }
            let resumable = program.run_resumable(entry, args, opts);
            assert_eq!(resumable.reply, baseline.reply, "reply mismatch on run_resumable for {entry}");
            assert_eq!(resumable.error.as_ref().map(Error::code), baseline.error.as_ref().map(Error::code), "error code mismatch on run_resumable for {entry}: got={:?} baseline={:?}", resumable.error, baseline.error);
            assert_eq!(resumable.output, baseline.output, "output mismatch on run_resumable for {entry}");
            baseline
        };

        // 1. Return value + stdout output in scalar loop with branches.
        let loop_src = r#"
            main(n: i64): i64 ->
                acc: i64 = 0,
                i: i64 = 0,
                while i < n {
                    if i == 2 -> begin print("two:") end end,
                    acc = acc + i * 3,
                    i = i + 1
                },
                print("done"),
                return acc
            .
        "#;
        let ok = assert_all_match(loop_src, "main", &[Value::I64(6)], Options::default());
        assert_eq!(ok.reply, Some(Value::I64(45)));
        assert_eq!(ok.output, b"two:done");

        // 2. Division by zero fault + pre-fault stdout prefix.
        let div0_src = r#"
            main(d: i64): i64 ->
                print("before-div:"),
                return 100 / d
            .
        "#;
        let div0 = assert_all_match(div0_src, "main", &[Value::I64(0)], Options::default());
        assert!(matches!(div0.error, Some(Error::Runtime(_))), "got {:?}", div0.error);
        assert_eq!(div0.output, b"before-div:");

        // 3. Checked overflow fault + pre-fault stdout prefix.
        let ovf_src = r#"
            main(x: i64): i64 ->
                print("before-ovf:"),
                return x + 1
            .
        "#;
        let ovf = assert_all_match(ovf_src, "main", &[Value::I64(i64::MAX)], Options::default());
        assert!(matches!(ovf.error, Some(Error::Runtime(_))), "got {:?}", ovf.error);
        assert_eq!(ovf.output, b"before-ovf:");

        // 4. Vector out-of-bounds fault + pre-fault stdout prefix.
        let oob_src = r#"
            main(): i64 ->
                v: Vec<i64> = vec_new(),
                vec_push(v, 7),
                print("before-oob:"),
                return v[5]
            .
        "#;
        let oob = assert_all_match(oob_src, "main", &[], Options::default());
        assert_eq!(oob.error.as_ref().map(Error::code), Some("E_INVALID_VALUE"), "got {:?}", oob.error);
        assert_eq!(oob.output, b"before-oob:");

        // 5. Recursion DepthExceeded parity.
        let depth_src = r#"
            rec(n: u64): u64 ->
                if n == 0 -> begin return 0 end end,
                return 1 + rec(n - 1)
            .
            main(n: u64): u64 -> return rec(n) .
        "#;
        let dep = assert_all_match(
            depth_src,
            "main",
            &[Value::U64(40)],
            Options { max_depth: 16, ..Options::default() },
        );
        assert_eq!(dep.error, Some(Error::DepthExceeded));

        // 6. Stacktrace parity across call chain.
        let trace_src = r#"
            leaf(): String -> return std::debug::stacktrace() .
            mid(): String -> return leaf() .
            main(): String -> return mid() .
        "#;
        let tr = assert_all_match(trace_src, "main", &[], Options::default());
        let Some(Value::Text(t)) = tr.reply else { panic!("expected String trace") };
        assert!(t.contains("main") && t.contains("mid") && t.contains("leaf"), "trace={t}");
    }
}
