//! Specialize a verified, stateless local-send loop over two u64 counters.
//! Match the complete lowered control flow. Anything else stays on normal JIT
//! execution. We retain the frame's fuel, cancellation, memory and slice
//! accounting and publish each message independently.
use super::*;
use celc_mir::nested::{Binary, Block, Exit, Op, Reg};
use std::cell::Cell;

pub(super) struct Plan {
    receiver: Reg,
    count: Reg,
    start: u64,
    payload: u64,
    callee: String,
    peaks: [usize; 3],
}
pub(super) struct Run {
    plan: Arc<Plan>,
    index: u64,
    count: u64,
    domain: u64,
    slot: u64,
    setup: bool,
}
fn phi(b: &nested::BasicBlock, d: Reg, a: Reg, c: Reg) -> bool {
    b.operations.iter().any(|o|matches!(o,Op::Phi{dest,sources} if *dest==d&&sources.len()==2&&sources.contains(&(Block(0),a))&&sources.contains(&(Block(2),c))))
}
impl Plan {
    pub(super) fn prepare(e: &Arc<Executable>) -> Option<Arc<Self>> {
        if !Frame::is_single_segment_complete(e) || e.program().functions().len() != 1 {
            return None;
        }
        let f = &e.program().entry().segments()[0].function;
        let [init, head, body, exit] = f.blocks.as_slice() else {
            return None;
        };
        let [receiver, count] = f.parameters.as_slice() else {
            return None;
        };
        let [ValueShape::Struct { name, fields }, ValueShape::U64] =
            f.signature.parameters.as_slice()
        else {
            return None;
        };
        if !name.starts_with("__cel_local_ref_")
            || fields.len() != 2
            || fields.iter().any(|(_, s)| *s != ValueShape::U64)
        {
            return None;
        }
        let [
            Op::Const {
                dest: initial,
                value: Value::U64(start),
            },
        ] = init.operations.as_slice()
        else {
            return None;
        };
        let [
            Op::Phi { .. },
            Op::Phi { .. },
            Op::Phi { .. },
            Op::Binary {
                dest: cond,
                op: Binary::Less,
                left: index,
                right: limit,
            },
        ] = head.operations.as_slice()
        else {
            return None;
        };
        let [
            Op::Const {
                dest: msg,
                value: Value::U64(payload),
            },
            Op::CallUnit { name: callee, args },
            Op::Const {
                dest: one,
                value: Value::U64(1),
            },
            Op::Binary {
                dest: next,
                op: Binary::Add,
                left: i,
                right: step,
            },
        ] = body.operations.as_slice()
        else {
            return None;
        };
        let [route, out] = args.as_slice() else {
            return None;
        };
        let [
            Op::Record {
                dest: record,
                fields,
            },
        ] = exit.operations.as_slice()
        else {
            return None;
        };
        if i != index
            || step != one
            || out != msg
            || !celc_async_mir::owned::is_direct_send(callee)
            || !phi(head, *route, *receiver, *route)
            || !phi(head, *limit, *count, *limit)
            || !phi(head, *index, *initial, *next)
            || init.exit != Some(Exit::Jump(Block(1)))
            || body.exit != Some(Exit::Jump(Block(1)))
            || head.exit
                != Some(Exit::Branch {
                    condition: *cond,
                    yes: Block(2),
                    no: Block(3),
                })
            || fields.as_slice() != [*limit]
            || exit.exit != Some(Exit::Return(*record))
            || crate::jit_fuel::Schedule::new(f, true).costs != [1, 0, 0, 0]
        {
            return None;
        }
        let mut p = Self {
            receiver: *receiver,
            count: *count,
            start: *start,
            payload: *payload,
            callee: callee.clone(),
            peaks: [0; 3],
        };
        // Shadow the normal frame with an isolated, side-effect-free host. For
        // this exact loop, scalar registers and the fixed ActorRef shape make
        // peak memory steady once the loop has executed twice.
        for n in 0..=3 {
            let end = p.start.checked_add(n)?;
            let stats = p.probe(e, end, n)?;
            if n == 3 && stats.peak_memory_bytes != p.peaks[2] {
                return None;
            }
            p.peaks[n.min(2) as usize] = stats.peak_memory_bytes;
        }
        Some(Arc::new(p))
    }
    fn probe(&self, e: &Arc<Executable>, end: u64, n: u64) -> Option<crate::eval::Stats> {
        let code = Arc::new(CodeImage::new(0, [0; 32], 0, ()));
        let args = [
            Value::Record(vec![Value::U64(9), Value::U64(13)]),
            Value::U64(end),
        ];
        let mut f = Frame::with_executable(code, Arc::clone(e), &args, Options::default()).ok()?;
        let initial = f.statistics().fuel_used;
        let h = Shadow {
            plan: self,
            seen: Cell::new(0),
        };
        let Poll::Complete(Some(Value::Record(result))) = f.poll_with_send(256, Some(&h)) else {
            return None;
        };
        let s = f.statistics();
        (result == [Value::U64(end)]
            && h.seen.get() == n
            && s.steps == 1 + n
            && s.fuel_used == initial + 1 + n
            && s.max_depth == 1)
            .then_some(s)
    }
    fn peak(&self, count: u64) -> usize {
        self.peaks[count.saturating_sub(self.start).min(2) as usize]
    }
}
struct Shadow<'a> {
    plan: &'a Plan,
    seen: Cell<u64>,
}
impl DirectSendHost for Shadow<'_> {
    fn send_inline(
        &self,
        name: &str,
        d: u64,
        s: u64,
        msg: DirectArgs,
        _: &Options,
    ) -> Result<(), Fault> {
        if name != self.plan.callee
            || d != 9
            || s != 13
            || msg.as_slice() != [Value::U64(self.plan.payload)]
        {
            return Err(Fault::InvalidPlan("shadow route mismatch".into()));
        }
        self.seen.set(self.seen.get() + 1);
        Ok(())
    }
}
fn begin(f: &Frame) -> Option<Box<Run>> {
    if f.trace_terminal
        || f.segment != 0
        || !f.parents.is_empty()
        || f.options.shared.is_some()
        || f.options.max_depth == 0
    {
        return None;
    }
    let p = f.executable.as_ref()?.local_loop.as_ref()?;
    let m = f.machine.as_ref()?;
    if m.cursor.block != 0 || m.cursor.entered || m.cursor.next_op != 0 {
        return None;
    }
    let Value::U64(n) = m.read_ref(p.count).ok()? else {
        return None;
    };
    let Value::Record(addr) = m.read_ref(p.receiver).ok()? else {
        return None;
    };
    if addr.capacity() != 2
        || p.peak(*n)
            > f.options
                .max_memory_bytes
    {
        return None;
    }
    let [Value::U64(d), Value::U64(s)] = addr.as_slice() else {
        return None;
    };
    Some(Box::new(Run {
        plan: Arc::clone(p),
        index: p.start,
        count: *n,
        domain: *d,
        slot: *s,
        setup: false,
    }))
}
#[cold]
fn effect_cursor(f: &mut Frame) {
    f.machine.as_mut().unwrap().cursor = crate::Cursor {
        block: 2,
        entered: true,
        next_op: 1,
        predecessor: Some(1),
    }
}
pub(super) fn poll(f: &mut Frame, budget: u32, host: Option<&dyn DirectSendHost>) -> Option<Poll> {
    let mut r = match f.local_loop.take() {
        Some(r) => r,
        None => {
            host?;
            begin(f)?
        }
    };
    let mut q = budget;
    f.stats.backend = "actor-send-loop";
    f.stats.jit_frames = "";
    if !r.setup {
        if let Err(error) = f.charge(1) {
            return Some(f.fail(error));
        }
        f.stats.steps += 1;
        q -= 1;
        r.setup = true;
    }
    let start = r.index;
    let peak = r.plan.peak(r.count);
    // The slice-local route (and any release ticket) is dropped even on yield.
    if q > 0 && r.index < r.count {
        if let Err(error) = f.charge(1) {
            effect_cursor(f);
            return Some(f.fail(error));
        }
        f.stats.steps += 1;
        let h = match host {
            Some(h) => h,
            None => {
                effect_cursor(f);
                return Some(f.fail(Error::Machine(Fault::InvalidValue(
                    "local Actor driver is not attached".into(),
                ))));
            }
        };
        let payload = r.plan.payload;
        let mut bound = match h.bind_scalar_send(&r.plan.callee, r.domain, r.slot, &f.options) {
            Ok(b) => b,
            Err(error) => {
                effect_cursor(f);
                return Some(f.fail(Error::Machine(error)));
            }
        };
        if let Some(route) = &mut bound {
            if f.options.cancel.is_none() {
                let first_sent = match route.send_repeat(payload, 1) {
                    Ok(n) => n,
                    Err(error) => {
                        effect_cursor(f);
                        return Some(f.fail(Error::Machine(error)));
                    }
                };
                r.index += u64::from(first_sent);
                q -= first_sent;
                if route.congested() {
                    q = 0;
                }
                while q > 0 && r.index < r.count {
                    if let Err(error) = f.check_control_throttled() {
                        effect_cursor(f);
                        f.stats.peak_memory_bytes = f.stats.peak_memory_bytes.max(peak);
                        return Some(f.fail(error));
                    }
                    let chunk = (r.count - r.index).min(u64::from(q)).min(64) as u32;
                    let sent = match route.send_repeat(payload, chunk) {
                        Ok(n) => n,
                        Err(error) => {
                            effect_cursor(f);
                            f.stats.peak_memory_bytes = f.stats.peak_memory_bytes.max(peak);
                            return Some(f.fail(Error::Machine(error)));
                        }
                    };
                    f.stats.fuel_used = f.stats.fuel_used.saturating_add(u64::from(sent));
                    f.stats.steps += u64::from(sent);
                    r.index += u64::from(sent);
                    q -= sent;
                    if route.congested() {
                        q = 0;
                        break;
                    }
                }
            } else {
                if let Err(error) = route.send(payload) {
                    effect_cursor(f);
                    return Some(f.fail(Error::Machine(error)));
                }
                r.index += 1;
                q -= 1;
                if route.congested() {
                    q = 0;
                }
                while q > 0 && r.index < r.count {
                    if let Err(error) = f.charge(1) {
                        effect_cursor(f);
                        f.stats.peak_memory_bytes = f.stats.peak_memory_bytes.max(peak);
                        return Some(f.fail(error));
                    }
                    f.stats.steps += 1;
                    if let Err(error) = route.send(payload) {
                        effect_cursor(f);
                        f.stats.peak_memory_bytes = f.stats.peak_memory_bytes.max(peak);
                        return Some(f.fail(Error::Machine(error)));
                    }
                    r.index += 1;
                    q -= 1;
                    if route.congested() {
                        q = 0;
                        break;
                    }
                }
            }
            if let Err(error) = route.finish() {
                effect_cursor(f);
                f.stats.peak_memory_bytes = f.stats.peak_memory_bytes.max(peak);
                return Some(f.fail(Error::Machine(error)));
            }
        } else {
            if let Err(error) = h.send_inline(
                &r.plan.callee,
                r.domain,
                r.slot,
                DirectArgs::One(Value::U64(payload)),
                &f.options,
            ) {
                effect_cursor(f);
                return Some(f.fail(Error::Machine(error)));
            }
            r.index += 1;
            q -= 1;
            while q > 0 && r.index < r.count {
                if let Err(error) = f.charge(1) {
                    effect_cursor(f);
                    f.stats.peak_memory_bytes = f.stats.peak_memory_bytes.max(peak);
                    return Some(f.fail(error));
                }
                f.stats.steps += 1;
                if let Err(error) = h.send_inline(
                    &r.plan.callee,
                    r.domain,
                    r.slot,
                    DirectArgs::One(Value::U64(payload)),
                    &f.options,
                ) {
                    effect_cursor(f);
                    f.stats.peak_memory_bytes = f.stats.peak_memory_bytes.max(peak);
                    return Some(f.fail(Error::Machine(error)));
                }
                r.index += 1;
                q -= 1;
            }
        }
    }
    if q > 0 {
        f.stats.peak_memory_bytes = f.stats.peak_memory_bytes.max(peak);
        return Some(
            match f.complete_segment(Some(Value::Record(vec![Value::U64(r.count)])), host) {
                Ok(p) => p,
                Err(e) => f.fail(e),
            },
        );
    }
    if start != r.index {
        effect_cursor(f);
        f.stats.peak_memory_bytes = f.stats.peak_memory_bytes.max(peak)
    }
    f.local_loop = Some(r);
    Some(Poll::Yielded)
}

#[cfg(test)]
#[test]
fn fused_send_loop_preserves_prefix_across_yield_fuel_and_cancel() {
    let source = "actor Receiver{ on Push(v:u64){} } actor Sender{ on Blast(target:ActorRef<Receiver>,count:u64)->u64{i:u64=0;while i<count{send(target,Receiver::Push(3));i+=1;}return count;} }";
    let ast = celc_actor::local_actor::prepare(&celc_parser::parse(source).unwrap()).unwrap();
    let image = Arc::new(CodeImage::new(1, [1; 32], 1, ()));
    let catalog = crate::local_actor::Catalog::compile(&ast, Arc::clone(&image)).unwrap();
    let e = Executable::prepare(Arc::new(
        catalog.plans()["Sender"]
            .handler_program(1)
            .unwrap()
            .clone(),
    ))
    .unwrap();
    let plan = e.local_loop.as_ref().expect("eligible test plan");
    let values = [
        Value::Record(vec![Value::U64(9), Value::U64(13)]),
        Value::U64(3),
    ];
    let frame = |o| Frame::with_executable(Arc::clone(&image), Arc::clone(&e), &values, o).unwrap();
    let h = Shadow {
        plan,
        seen: Cell::new(0),
    };
    let mut f = frame(Options::default());
    let init = f.statistics().fuel_used;
    let mut done = false;
    for _ in 0..8 {
        match f.poll_with_send(1, Some(&h)) {
            Poll::Yielded => {}
            Poll::Complete(Some(Value::Record(v))) => {
                assert_eq!(v, [Value::U64(3)]);
                done = true;
                break;
            }
            p => panic!("unexpected fused result {p:?}"),
        }
    }
    assert!(done);
    assert_eq!(h.seen.get(), 3);
    assert_eq!(f.statistics().fuel_used, init + 4);
    assert_eq!(f.statistics().backend, "actor-send-loop");
    let flag = Arc::new(AtomicBool::new(false));
    h.seen.set(0);
    let mut f = frame(Options {
        cancel: Some(Arc::clone(&flag)),
        ..Default::default()
    });
    assert!(matches!(f.poll_with_send(2, Some(&h)), Poll::Yielded));
    flag.store(true, Ordering::Release);
    assert!(matches!(
        f.poll_with_send(64, Some(&h)),
        Poll::Failed(Error::Cancelled)
    ));
    assert_eq!(h.seen.get(), 1);
}

#[cfg(test)]
#[test]
fn fused_send_falls_back_for_shared_fuel_and_preserves_host_errors() {
    use celc_mir::sum_layout::Value;
    let source = "actor Receiver{on Push(v:u64){}}
 actor Sender{on Blast(target:ActorRef<Receiver>,count:u64)->u64{
  i:u64=0;while i<count{send(target,Receiver::Push(3));i+=1;}return count;
 }}";
    let prepared = celc_actor::local_actor::prepare(&celc_parser::parse(source).unwrap()).unwrap();
    let image = Arc::new(CodeImage::new(1, [1; 32], 1, ()));
    let catalog = crate::local_actor::Catalog::compile(&prepared, Arc::clone(&image)).unwrap();
    let executable = Executable::prepare(Arc::new(
        catalog.plans()["Sender"]
            .handler_program(1)
            .unwrap()
            .clone(),
    ))
    .unwrap();
    assert!(executable.local_loop.is_some());
    let args = [
        Value::Record(vec![Value::U64(9), Value::U64(13)]),
        Value::U64(10),
    ];
    struct FullAfterOne(Cell<usize>);
    impl DirectSendHost for FullAfterOne {
        fn send_inline(
            &self,
            _: &str,
            _: u64,
            _: u64,
            _: DirectArgs,
            _: &Options,
        ) -> Result<(), Fault> {
            let prior = self.0.replace(self.0.get() + 1);
            if prior == 0 {
                Ok(())
            } else {
                Err(Fault::InvalidValue("mailbox full".into()))
            }
        }
    }
    let host = FullAfterOne(Cell::new(0));
    let mut fused = Frame::with_executable(
        Arc::clone(&image),
        Arc::clone(&executable),
        &args,
        Options::default(),
    )
    .unwrap();
    let mut ordinary = Frame::with_executable(
        image,
        executable,
        &args,
        Options {
            shared: Some(Arc::new(SharedBudget::new(1024))),
            ..Default::default()
        },
    )
    .unwrap();
    let result = fused.poll_with_send(64, Some(&host));
    assert!(
        matches!(result,Poll::Failed(Error::Machine(Fault::InvalidValue(ref s))) if s=="mailbox full")
    );
    assert_eq!(host.0.get(), 2);
    assert_eq!(fused.statistics().backend, "actor-send-loop");
    host.0.set(0);
    let result = ordinary.poll_with_send(64, Some(&host));
    assert!(
        matches!(result,Poll::Failed(Error::Machine(Fault::InvalidValue(ref s))) if s=="mailbox full")
    );
    assert_eq!(host.0.get(), 2);
    assert_ne!(ordinary.statistics().backend, "actor-send-loop");
    assert_eq!(
        ordinary.statistics().fuel_used,
        fused.statistics().fuel_used
    );
}
