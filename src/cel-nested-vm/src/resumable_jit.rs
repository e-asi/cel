//! Cooperative Cranelift code. Native basic blocks implement the guest CFG and
//! resume dispatch. Runtime primitives operate on the frame's owned values.
mod scalar;
mod budget;
pub(crate) use budget::PlannedBudget;
pub(crate) use scalar::{FrameMachine, Validated as ScalarValidated, ViewCache};
#[cfg(test)]
pub(crate) use scalar::{explain_scalar_skip, test_counters as scalar_test_counters};
use super::{Completed, Fault, Machine};
use celc_mir::nested::{Function, Op, Reg};
use celc_mir::vector_liveness::VectorPlan;

pub(crate) trait Host {
    fn machine(&mut self) -> &mut Machine;
    /// Returns true when the host enforces per-site budget yields (e.g. `Machine::poll`).
    fn check_every_site(&self) -> bool {
        false
    }
    /// Returns the slice work units consumed by this operation.
    fn before(&mut self, op: Option<&Op>, reduction: Option<crate::jit_fuel::Reduction>) -> Result<u32, Fault>;
    fn before_planned(&mut self, _plan: &PlannedBudget, op: Option<&Op>, reduction: Option<crate::jit_fuel::Reduction>) -> Result<u32, Fault> {
        self.before(op, reduction)
    }
    fn after(&mut self) -> Result<(), Fault>;
    fn call(&mut self, name: &str, args: &[Reg], dest: Option<Reg>, _budget: u32) -> Result<Option<u32>, Fault> {
        self.machine().begin_call(name, args, dest)?;
        Ok(None)
    }
    fn direct_send(&mut self, _name: &str, _args: &[Reg]) -> Result<(), Fault> {
        Err(Fault::InvalidValue("local Actor driver is not attached".into()))
    }
    /// Inline local `request`: returns `Ok(true)` if completed synchronously
    /// (writing `dest` and advancing cursor), or `Ok(false)` to suspend at
    /// `(block, next_op)` for async host/Driver handling.
    fn direct_sleep_ms(&mut self, _name: &str, _args: &[Reg]) -> Result<bool, Fault> {
        Err(Fault::InvalidValue("sleep_ms driver is not attached".into()))
    }
    fn direct_call(&mut self, _name: &str, _args: &[Reg], _dest: Reg) -> Result<bool, Fault> {
        Err(Fault::InvalidValue("local Actor driver is not attached".into()))
    }
    fn direct_request(&mut self, _name: &str, _args: &[Reg], _dest: Reg) -> Result<bool, Fault> {
        Err(Fault::InvalidValue("local Actor driver is not attached".into()))
    }
    /// A managed table point operation returns completion and consumed slice credit.
    fn table_point(&mut self, _name: &str, _args: &[Reg], _dest: Reg) -> Result<(bool, u32), Fault> {
        Err(Fault::InvalidValue("table Actor driver is not attached".into()))
    }
    /// Inline Packet4 batch read/write operation that suspends in-place without segment exit.
    fn packet4_io(&mut self, _name: &str, _args: &[Reg], _dest: Reg) -> Result<bool, Fault> {
        Err(Fault::InvalidValue("Packet4 I/O driver is not attached".into()))
    }
    /// Inline C1M process / gen_server operation that suspends in-place without segment exit.
    fn proc_point(&mut self, _name: &str, _args: &[Reg], _dest: Option<Reg>) -> Result<bool, Fault> {
        Err(Fault::InvalidValue("C1M process driver is not attached".into()))
    }
    #[inline]
    fn proc_point_fast(
        &mut self,
        name: &str,
        _fast_op: crate::owned_async::ProcFastOp,
        args: &[Reg],
        dest: Option<Reg>,
    ) -> Result<bool, Fault> {
        self.proc_point(name, args, dest)
    }
    /// Inline local `receive`: returns `Ok(true)` if reply already arrived
    /// (writing `dest` and advancing cursor), or `Ok(false)` to suspend at
    /// `(block, next_op)` waiting on the reply / timer.
    fn direct_receive(&mut self, _name: &str, _args: &[Reg], _dest: Reg) -> Result<bool, Fault> {
        Err(Fault::InvalidValue("local Actor driver is not attached".into()))
    }
    fn code_apply(&mut self, _args: &[Reg], _dest: Reg) -> Result<u32, Fault> {
        Err(Fault::InvalidValue("code server driver is not attached".into()))
    }
    fn returning(
        &mut self,
        reply: Option<Reg>,
        captures: Option<&[Reg]>,
    ) -> Result<Option<Completed>, Fault> {
        let m = self.machine();
        if let Some(captures) = captures {
            m.capture_return(reply, captures).map(Some)
        } else {
            let reply = reply.map(|r| m.take_return(r)).transpose()?;
            m.return_ordinary(reply)
        }
    }
}
pub(crate) enum Stop {
    Yielded,
    Switched,
    Complete(Completed),
    Await,
}

use crate::cranelift_jit::CodeMemory;
use crate::resumable_values::Primitive;
use cranelift_codegen::ir::{AbiParam, InstBuilder, MemFlags, types};
use cranelift_codegen::{isa::TargetIsa, settings};
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext, Switch};
use cranelift_jit::{JITBuilder, JITModule};
use cranelift_module::{Linkage, Module};
use std::collections::HashMap;
use std::sync::{Arc, OnceLock};
use celc_mir::nested::{Binary, Exit};
use celc_mir::sum_layout::{Value, ValueShape};

const FAILED: u32 = u32::MAX;
const YIELDED: u32 = 2;
const SWITCHED: u32 = 3;
const COMPLETE: u32 = 4;
const ARITHMETIC: u32 = 5;
const AWAIT: u32 = 6;
#[repr(C)]
struct Execution<'a> {
    budget: u32,
    step_mode: u8,
    scalar_handoff: u8,
    left: u64,
    right: u64,
    host: &'a mut dyn Host,
    error: Option<Fault>,
    complete: Option<Completed>,
}
type Entry = unsafe extern "C" fn(&mut Execution<'_>, u32) -> u32;
type Action = Box<dyn Fn(&mut Execution<'_>) -> Result<u32, Fault> + Send + Sync>;

type DirectEntry = extern "C" fn(&mut Execution<'_>, &DirectCall) -> u32;
struct DirectCall {
    entry: DirectEntry,
    name: Box<str>,
    args: Box<[Reg]>,
    dest: Reg,
    proc_fast_op: crate::owned_async::ProcFastOp,
}
enum SiteAction {
    General(Action),
    Direct(Box<DirectCall>),
}
struct Site {
    budget: Option<PlannedBudget>,
    reduction: Option<crate::jit_fuel::Reduction>,
    operation: Option<Op>,
    action: SiteAction,
}
impl Site {
    fn direct(&self) -> bool { matches!(&self.action, SiteAction::Direct(_)) }
}
extern "C" fn invoke(exec: &mut Execution<'_>, site: &Site) -> u32 {
    boundary(exec, |exec| {
        let SiteAction::General(action) = &site.action else {
            return Err(Fault::InvalidPlan("direct Actor site used generic entry".into()));
        };
        let spent = if let Some(plan) = &site.budget {
            exec.host.before_planned(plan, site.operation.as_ref(), site.reduction)?
        } else {
            exec.host.before(site.operation.as_ref(), site.reduction)?
        };
        exec.budget = exec.budget.saturating_sub(spent);
        action(exec)
    })
}
// The compiled site chooses its concrete entry and immutable metadata.
extern "C" fn invoke_send(exec: &mut Execution<'_>, call: &DirectCall) -> u32 {
    boundary(exec, |exec| {
        exec.budget = exec.budget.saturating_sub(1);
        exec.host.direct_send(&call.name, &call.args)?;
        Ok(0)
    })
}
extern "C" fn invoke_sleep_ms(exec: &mut Execution<'_>, call: &DirectCall) -> u32 {
    boundary(exec, |exec| {
        exec.budget = exec.budget.saturating_sub(1);
        Ok(if exec.host.direct_sleep_ms(&call.name, &call.args)? { 0 } else { AWAIT })
    })
}
extern "C" fn invoke_call(exec: &mut Execution<'_>, call: &DirectCall) -> u32 {
    boundary(exec, |exec| {
        exec.budget = exec.budget.saturating_sub(1);
        Ok(if exec.host.direct_call(&call.name, &call.args, call.dest)? { 0 } else { AWAIT })
    })
}
extern "C" fn invoke_request(exec: &mut Execution<'_>, call: &DirectCall) -> u32 {
    boundary(exec, |exec| {
        exec.budget = exec.budget.saturating_sub(1);
        Ok(if exec.host.direct_request(&call.name, &call.args, call.dest)? { 0 } else { AWAIT })
    })
}
extern "C" fn invoke_table_point(exec: &mut Execution<'_>, call: &DirectCall) -> u32 {
    boundary(exec, |exec| {
        let (done, spent) = exec.host.table_point(&call.name, &call.args, call.dest)?;
        exec.budget = exec.budget.saturating_sub(spent);
        Ok(if done { 0 } else { AWAIT })
    })
}
extern "C" fn invoke_packet4_io(exec: &mut Execution<'_>, call: &DirectCall) -> u32 {
    boundary(exec, |exec| {
        exec.budget = exec.budget.saturating_sub(1);
        Ok(if exec.host.packet4_io(&call.name, &call.args, call.dest)? { 0 } else { AWAIT })
    })
}
extern "C" fn invoke_proc_point(exec: &mut Execution<'_>, call: &DirectCall) -> u32 {
    boundary(exec, |exec| {
        exec.budget = exec.budget.saturating_sub(1);
        Ok(if exec.host.proc_point_fast(&call.name, call.proc_fast_op, &call.args, Some(call.dest))? { 0 } else { AWAIT })
    })
}
extern "C" fn invoke_proc_point_unit(exec: &mut Execution<'_>, call: &DirectCall) -> u32 {
    boundary(exec, |exec| {
        exec.budget = exec.budget.saturating_sub(1);
        Ok(if exec.host.proc_point_fast(&call.name, call.proc_fast_op, &call.args, None)? { 0 } else { AWAIT })
    })
}
extern "C" fn invoke_receive(exec: &mut Execution<'_>, call: &DirectCall) -> u32 {
    boundary(exec, |exec| {
        exec.budget = exec.budget.saturating_sub(1);
        Ok(if exec.host.direct_receive(&call.name, &call.args, call.dest)? { 0 } else { AWAIT })
    })
}
extern "C" fn invoke_code_apply(exec: &mut Execution<'_>, call: &DirectCall) -> u32 {
    boundary(exec, |exec| {
        exec.budget = exec.budget.saturating_sub(1);
        exec.host.code_apply(&call.args, call.dest)
    })
}
fn boundary(
    exec: &mut Execution<'_>,
    action: impl FnOnce(&mut Execution<'_>) -> Result<u32, Fault>,
) -> u32 {
    match catch_native_fault(|| action(exec)) {
        Ok(code) => code,
        Err(error) => {
            exec.error = Some(error);
            FAILED
        }
    }
}

fn catch_native_fault<T>(action: impl FnOnce() -> Result<T, Fault>) -> Result<T, Fault> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(action)).unwrap_or_else(|_| {
        Err(Fault::InvalidPlan("panic in resumable native primitive".into()))
    })
}
fn entry_site(
    block_id: usize,
    block: &celc_mir::nested::BasicBlock,
    plan: Option<&VectorPlan>,
) -> Result<Site, String> {
    use celc_mir::vector_liveness::{Phi, PhiEdge, Transfer};
    let Some(Op::Phi { sources, .. }) = block.operations.first() else {
        return Ok(Site {
            budget: None,
            reduction: None,
            operation: None,
            action: SiteAction::General(Box::new(|exec| {
                let m = exec.host.machine();
                m.cursor.next_op = 0;
                m.cursor.entered = true;
                exec.host.after()?;
                Ok(0)
            })),
        });
    };
    let mut edges = Vec::with_capacity(sources.len());
    for &(pred, _) in sources {
        let edge = if let Some(edge) = plan.and_then(|p| p.phi_edge(block_id, pred.0)) {
            PhiEdge {
                assignments: edge.assignments.clone(),
                requires_staging: edge.requires_staging,
            }
        } else {
            let mut assignments = Vec::new();
            for op in &block.operations {
                let Op::Phi { dest, sources } = op else { break };
                let &(_, source) = sources
                    .iter()
                    .find(|(from, _)| *from == pred)
                    .ok_or("missing predecessor in verified Phi")?;
                assignments.push(Phi {
                    source,
                    dest: *dest,
                    transfer: Transfer::Copy,
                });
            }
            let requires_staging = assignments.iter().enumerate().any(|(i, phi)| {
                assignments[..i]
                    .iter()
                    .any(|prev| prev.source != prev.dest && prev.dest == phi.source)
            });
            PhiEdge {
                assignments,
                requires_staging,
            }
        };
        edges.push((pred.0, edge));
    }
    Ok(Site {
        budget: None,
        reduction: None,
        operation: None,
        action: SiteAction::General(Box::new(move |exec| {
            let m = exec.host.machine();
            let (_, edge) = edges
                .iter()
                .find(|(pred, _)| Some(*pred) == m.cursor.predecessor)
                .ok_or_else(|| Fault::InvalidPlan("missing native Phi predecessor".into()))?;
            m.enter_phi_edge(edge)?;
            exec.host.after()?;
            Ok(0)
        })),
    })
}
fn runtime_op(op: &Op, primitive: Primitive, managed: bool) -> Site {
    // Managed preflight reserves four times the operand bytes. These
    // primitives leave call depth unchanged and the combined size of their
    // destination values fits within that reservation.
    let preflight_covers_outputs = managed && match op {
        Op::Clone { .. } | Op::VecClone { .. } | Op::Field { .. }
        | Op::Extract { .. } | Op::Len { .. } | Op::Capacity { .. }
        | Op::VecPop { .. } | Op::Make { .. } | Op::Test { .. }
        | Op::Equal { .. } | Op::Unary { .. } | Op::Binary { .. }
        | Op::MapGet { .. } => true,
        Op::Record { fields, .. } => !fields.is_empty(),
        _ => false,
    };
    Site {
        budget: None,
        reduction: None,
        operation: Some(op.clone()),
        action: SiteAction::General(Box::new(move |exec| {
            let m = exec.host.machine();
            primitive(m)?;
            m.cursor.next_op += 1;
            if !preflight_covers_outputs {
                exec.host.after()?;
            }
            Ok(0)
        })),
    }
}
/// Pure value builtins cannot switch frames. Pre-resolve their builtin ID and
/// verify register shapes once at compile time so execution stays inside the
/// compiled body without `SWITCHED` frame-loop bounces or name lookups.
fn value_builtin_site(op: &Op, function: &Function) -> Option<Site> {
    use celc_parser::value_builtins::ValueBuiltin;
    let Op::Call { name, args, dest } = op else { return None };
    let builtin = ValueBuiltin::from_name(name)?;
    let signature = celc_mir::nested::value_intrinsic_signature(name)?;
    if signature.result.as_ref() != function.kinds.get(dest.0)
        || args.len() != signature.parameters.len()
        || args.len() > 6
        || !args.iter().zip(&signature.parameters).all(|(reg, shape)| function.kinds.get(reg.0) == Some(shape))
    {
        return None;
    }
    let dest = *dest;
    let mut regs = [Reg(0); 6];
    let argc = args.len();
    regs[..argc].copy_from_slice(args);
    Some(Site {
        budget: None,
        reduction: None,
        operation: Some(op.clone()),
        action: SiteAction::General(Box::new(move |exec| {
            let m = exec.host.machine();
            let mut values = [&Value::None; 6];
            for i in 0..argc {
                values[i] = m.read_ref(regs[i])?;
            }
            let value = celc_mir::codecs::execute_builtin(builtin, &values[..argc])
                .map_err(Fault::InvalidValue)?;
            m.write(dest, value)?;
            m.cursor.next_op += 1;
            exec.host.after()?;
            Ok(if exec.budget == 0 { YIELDED } else { 0 })
        })),
    })
}
/// Heap/Owned pack & unpack codecs cannot switch frames. Pre-resolve `Prepared`
/// and verify register shapes once at compile time so execution stays inside
/// the compiled body without global cache locks, shape re-validation, or
/// `SWITCHED` frame-loop bounces.
fn heap_codec_site(
    op: &Op,
    function: &Function,
    plan: Option<&VectorPlan>,
    block_id: usize,
    index: usize,
) -> Option<Site> {
    let Op::Call { name, args, dest } = op else { return None };
    if args.len() != 1 || !celc_mir::heap_codec::is_builtin(name) {
        return None;
    }
    let prepared = celc_mir::heap_codec::prepared(name).ok()?;
    let sig = prepared.signature();
    let source = args[0];
    let dest = *dest;
    if sig.parameters.len() != 1
        || sig.result.as_ref() != function.kinds.get(dest.0)
        || function.kinds.get(source.0) != Some(&sig.parameters[0])
    {
        return None;
    }
    let moved = plan.is_some_and(|p| (p.call_move_mask(block_id, index) & 1) != 0);
    Some(runtime_op(op, Box::new(move |m| {
        let value = if moved {
            let arg = m.take_return(source)?;
            prepared.execute_lazy_owned(arg)
        } else {
            let arg = m.read_ref(source)?;
            prepared.execute_lazy(&[arg])
        }.map_err(Fault::InvalidValue)?;
        m.store(dest, value)
    }), false))
}
/// Compiler-generated `__cel_heap_new_*` and `__cel_heap_unbox_*` adapters
/// only wrap/unwrap the single-field carrier struct around the private heap
/// codec. Inlining them into the caller's compiled body avoids helper frame
/// push/pop and `SWITCHED` loop bounces while preserving exact `max_depth`,
/// memory, and move-on-last-use semantics.
fn heap_adapter_site(
    op: &Op,
    function: &Function,
    plan: Option<&VectorPlan>,
    helpers: Option<&HashMap<String, Arc<Function>>>,
    block_id: usize,
    index: usize,
) -> Option<Site> {
    let Op::Call { name, args, dest } = op else { return None };
    if args.len() != 1 {
        return None;
    }
    let is_new = name.starts_with("__cel_heap_new_");
    let is_unbox = !is_new && name.starts_with("__cel_heap_unbox_");
    if !is_new && !is_unbox {
        return None;
    }
    let callee = helpers?.get(name)?;
    if callee.parameters.len() != 1 || callee.recoverable || !callee.captures.is_empty() {
        return None;
    }
    let mut codec_name: Option<&str> = None;
    for block in &callee.blocks {
        for inner in &block.operations {
            if let Op::Call { name: inner_name, .. } = inner {
                if celc_mir::heap_codec::is_builtin(inner_name) {
                    if codec_name.is_some() {
                        return None;
                    }
                    codec_name = Some(inner_name.as_str());
                } else {
                    return None;
                }
            }
        }
    }
    let prepared = celc_mir::heap_codec::prepared(codec_name?).ok()?;
    let sig = prepared.signature();
    if sig.parameters.len() != 1 {
        return None;
    }
    let source = args[0];
    let dest = *dest;
    let moved = plan.is_some_and(|p| (p.call_move_mask(block_id, index) & 1) != 0);
    if is_new {
        if function.kinds.get(source.0) != Some(&sig.parameters[0]) {
            return None;
        }
        let Some(ValueShape::Result(ok_shape, err_shape)) = function.kinds.get(dest.0) else {
            return None;
        };
        let Some(ValueShape::Result(codec_ok, codec_err)) = sig.result.as_ref() else {
            return None;
        };
        if err_shape != codec_err {
            return None;
        }
        let ValueShape::Struct { fields, .. } = ok_shape.as_ref() else {
            return None;
        };
        if fields.len() != 1 || fields[0].0 != "__cel_heap_bytes" || &fields[0].1 != codec_ok.as_ref() {
            return None;
        }
        Some(runtime_op(op, Box::new(move |m| {
            let raw = if moved {
                prepared.execute_lazy_owned(m.take_return(source)?)
            } else {
                prepared.execute_lazy(&[m.read_ref(source)?])
            }.map_err(Fault::InvalidValue)?;
            let wrapped = match raw {
                Value::Ok(bytes) => Value::Ok(Box::new(Value::Record(vec![*bytes]))),
                other => other,
            };
            m.store(dest, wrapped)
        }), false))
    } else {
        if sig.result.as_ref() != function.kinds.get(dest.0) {
            return None;
        }
        let Some(ValueShape::Struct { fields, .. }) = function.kinds.get(source.0) else {
            return None;
        };
        if fields.len() != 1 || fields[0].0 != "__cel_heap_bytes" || fields[0].1 != sig.parameters[0] {
            return None;
        }
        Some(runtime_op(op, Box::new(move |m| {
            let result = if moved {
                let Value::Record(mut fields) = m.take_return(source)? else {
                    return Err(Fault::InvalidPlan("heap unbox requires carrier struct".into()));
                };
                let bytes = fields.pop()
                    .ok_or_else(|| Fault::InvalidPlan("heap carrier missing field".into()))?;
                prepared.execute_lazy_owned(bytes)
            } else {
                let Value::Record(fields) = m.read_ref(source)? else {
                    return Err(Fault::InvalidPlan("heap unbox requires carrier struct".into()));
                };
                let bytes = fields.first()
                    .ok_or_else(|| Fault::InvalidPlan("heap carrier missing field".into()))?;
                prepared.execute_lazy(&[bytes])
            }.map_err(Fault::InvalidValue)?;
            m.store(dest, result)
        }), false))
    }
}
fn verify_std_list_shape(list_shape: &ValueShape) -> Option<&ValueShape> {
    let ValueShape::Enum { variants, .. } = list_shape else { return None };
    if variants.len() != 2 || variants[0].0 != "Empty" || variants[0].1.is_some() || variants[1].0 != "Cons" {
        return None;
    }
    let ValueShape::Struct { fields, .. } = variants[1].1.as_ref()? else { return None };
    if fields.len() != 2 || fields[0].0 != "head" || fields[1].0 != "tail" {
        return None;
    }
    let ValueShape::Struct { fields: carrier, .. } = &fields[1].1 else { return None };
    if carrier.len() != 1 || carrier[0].0 != "__cel_heap_bytes" || carrier[0].1 != ValueShape::Binary {
        return None;
    }
    Some(&fields[0].1)
}
/// Specialized inline sites for monomorphized `std_list:cons` and `std_list:uncons`.
/// Verifies the exact stdlib enum/struct layout and underlying `heap_codec`
/// adapter at compile time, then executes directly inside the caller's compiled
/// body with move-on-last-use semantics (eliminating 2 nested helper frames,
/// 4 `SWITCHED` bounces, and the 20-block decision tree in `uncons`).
fn std_list_site(
    op: &Op,
    function: &Function,
    plan: Option<&VectorPlan>,
    helpers: Option<&HashMap<String, Arc<Function>>>,
    block_id: usize,
    index: usize,
) -> Option<Site> {
    let Op::Call { name, args, dest } = op else { return None };
    let is_cons = name.starts_with("__cel_mono___cel_mod_3_std_4_list__cons__") && args.len() == 2;
    let is_uncons = !is_cons && name.starts_with("__cel_mono___cel_mod_3_std_4_list__uncons__") && args.len() == 1;
    let is_read_pattern_tail = !is_cons
        && !is_uncons
        && name.starts_with("__cel_mono___cel_mod_3_std_4_list__read_pattern_tail__")
        && args.len() == 1;
    if !is_cons && !is_uncons && !is_read_pattern_tail {
        return None;
    }
    let helpers = helpers?;
    let callee = helpers.get(name)?;
    if callee.recoverable || !callee.captures.is_empty() {
        return None;
    }
    let expected_adapter = if is_cons { "__cel_heap_new_" } else { "__cel_heap_unbox_" };
    let mut adapter_name: Option<&str> = None;
    for block in &callee.blocks {
        for inner in &block.operations {
            if let Op::Call { name: inner_name, .. } = inner {
                if inner_name.starts_with(expected_adapter) {
                    if adapter_name.is_some() {
                        return None;
                    }
                    adapter_name = Some(inner_name.as_str());
                } else {
                    return None;
                }
            }
        }
    }
    let adapter = helpers.get(adapter_name?)?;
    let mut codec_name: Option<&str> = None;
    for block in &adapter.blocks {
        for inner in &block.operations {
            if let Op::Call { name: inner_name, .. } = inner {
                if celc_mir::heap_codec::is_builtin(inner_name) {
                    if codec_name.is_some() {
                        return None;
                    }
                    codec_name = Some(inner_name.as_str());
                } else {
                    return None;
                }
            }
        }
    }
    let prepared = celc_mir::heap_codec::prepared(codec_name?).ok()?;
    let sig = prepared.signature();
    if sig.parameters.len() != 1 {
        return None;
    }
    let dest = *dest;
    let move_mask = plan.map_or(0u64, |p| p.call_move_mask(block_id, index));
    if is_cons {
        let head_reg = args[0];
        let tail_reg = args[1];
        let list_shape = function.kinds.get(tail_reg.0)?;
        let elem_shape = verify_std_list_shape(list_shape)?;
        if function.kinds.get(head_reg.0) != Some(elem_shape)
            || &sig.parameters[0] != list_shape
            || sig.result.as_ref() != Some(&ValueShape::Result(Box::new(ValueShape::Binary), Box::new(ValueShape::HeapText)))
            || function.kinds.get(dest.0) != Some(&ValueShape::Result(Box::new(list_shape.clone()), Box::new(ValueShape::HeapText)))
        {
            return None;
        }
        let move_head = (move_mask & 1) != 0;
        let move_tail = (move_mask & 2) != 0;
        Some(runtime_op(op, Box::new(move |m| {
            let head = if move_head { m.take_return(head_reg)? } else { m.read(head_reg)? };
            let raw = if move_tail {
                prepared.execute_lazy_owned(m.take_return(tail_reg)?)
            } else {
                prepared.execute_lazy(&[m.read_ref(tail_reg)?])
            }.map_err(Fault::InvalidValue)?;
            let wrapped = match raw {
                Value::Ok(bytes) => Value::Ok(Box::new(Value::Variant {
                    tag: 1,
                    payload: Some(Box::new(Value::Record(vec![head, Value::Record(vec![*bytes])]))),
                })),
                other => other,
            };
            m.store(dest, wrapped)
        }), false))
    } else if is_read_pattern_tail {
        let carrier_reg = args[0];
        let list_shape = function.kinds.get(dest.0)?;
        let _elem_shape = verify_std_list_shape(list_shape)?;
        let ValueShape::Struct { fields: carrier_fields, .. } = function.kinds.get(carrier_reg.0)? else {
            return None;
        };
        if carrier_fields.len() != 1 || carrier_fields[0].1 != ValueShape::Binary {
            return None;
        }
        if sig.parameters[0] != ValueShape::Binary
            || sig.result.as_ref() != Some(&ValueShape::Result(Box::new(list_shape.clone()), Box::new(ValueShape::HeapText)))
        {
            return None;
        }
        let move_carrier = (move_mask & 1) != 0;
        Some(runtime_op(op, Box::new(move |m| {
            let unboxed = if move_carrier {
                let Value::Record(mut carrier) = m.take_return(carrier_reg)? else {
                    return Err(Fault::InvalidPlan("std_list Heap carrier must be Record".into()));
                };
                let bytes = carrier
                    .pop()
                    .ok_or_else(|| Fault::InvalidPlan("std_list Heap carrier missing field".into()))?;
                prepared.execute_lazy_owned(bytes).map_err(Fault::InvalidValue)?
            } else {
                let Value::Record(carrier) = m.read_ref(carrier_reg)? else {
                    return Err(Fault::InvalidPlan("std_list Heap carrier must be Record".into()));
                };
                let bytes = carrier
                    .first()
                    .ok_or_else(|| Fault::InvalidPlan("std_list Heap carrier missing field".into()))?;
                prepared.execute_lazy(&[bytes]).map_err(Fault::InvalidValue)?
            };
            match unboxed {
                Value::Ok(rest) => m.store(dest, crate::unbox_value(rest)),
                Value::Err(_) => Err(Fault::ExplicitTrap),
                _ => Err(Fault::InvalidPlan("std_list heap_unbox returned non-Result".into())),
            }
        }), false))
    } else {
        let list_reg = args[0];
        let list_shape = function.kinds.get(list_reg.0)?;
        let elem_shape = verify_std_list_shape(list_shape)?;
        if sig.parameters[0] != ValueShape::Binary
            || sig.result.as_ref() != Some(&ValueShape::Result(Box::new(list_shape.clone()), Box::new(ValueShape::HeapText)))
        {
            return None;
        }
        let Some(ValueShape::Result(ok_opt, err_shape)) = function.kinds.get(dest.0) else { return None };
        if err_shape.as_ref() != &ValueShape::HeapText {
            return None;
        }
        let ValueShape::Option(pair_shape) = ok_opt.as_ref() else { return None };
        let ValueShape::Struct { fields: pair_fields, .. } = pair_shape.as_ref() else { return None };
        if pair_fields.len() != 2 || &pair_fields[0].1 != elem_shape || &pair_fields[1].1 != list_shape {
            return None;
        }
        let move_list = (move_mask & 1) != 0;
        Some(runtime_op(op, Box::new(move |m| {
            if move_list {
                match m.take_return(list_reg)? {
                    Value::Variant { tag: 0, payload: None } => {
                        m.store(dest, Value::Ok(Box::new(Value::None)))
                    }
                    Value::Variant { tag: 1, payload: Some(link) } => {
                        let Value::Record(mut fields) = *link else {
                            return Err(Fault::InvalidPlan("std_list Cons payload must be Link struct".into()));
                        };
                        if fields.len() != 2 {
                            return Err(Fault::InvalidPlan("std_list Link field count mismatch".into()));
                        }
                        let Value::Record(mut carrier) = fields.pop().unwrap() else {
                            return Err(Fault::InvalidPlan("std_list Link tail must be Heap carrier".into()));
                        };
                        let head = fields.pop().unwrap();
                        let bytes = carrier.pop()
                            .ok_or_else(|| Fault::InvalidPlan("std_list Heap carrier missing field".into()))?;
                        let unboxed = prepared.execute_lazy_owned(bytes).map_err(Fault::InvalidValue)?;
                        let wrapped = match unboxed {
                            Value::Ok(rest) => Value::Ok(Box::new(Value::Some(Box::new(Value::Record(vec![head, *rest]))))),
                            other => other,
                        };
                        m.store(dest, wrapped)
                    }
                    _ => Err(Fault::InvalidPlan("std_list:uncons requires List enum".into())),
                }
            } else {
                let (head, raw) = match m.read_ref(list_reg)? {
                    Value::Variant { tag: 0, payload: None } => {
                        return m.store(dest, Value::Ok(Box::new(Value::None)));
                    }
                    Value::Variant { tag: 1, payload: Some(link) } => {
                        let Value::Record(fields) = link.as_ref() else {
                            return Err(Fault::InvalidPlan("std_list Cons payload must be Link struct".into()));
                        };
                        if fields.len() != 2 {
                            return Err(Fault::InvalidPlan("std_list Link field count mismatch".into()));
                        }
                        let Value::Record(carrier) = &fields[1] else {
                            return Err(Fault::InvalidPlan("std_list Link tail must be Heap carrier".into()));
                        };
                        let bytes = carrier.first()
                            .ok_or_else(|| Fault::InvalidPlan("std_list Heap carrier missing field".into()))?;
                        let head = fields[0].clone();
                        let raw = prepared.execute_lazy(&[bytes]).map_err(Fault::InvalidValue)?;
                        (head, raw)
                    }
                    _ => return Err(Fault::InvalidPlan("std_list:uncons requires List enum".into())),
                };
                let wrapped = match raw {
                    Value::Ok(rest) => Value::Ok(Box::new(Value::Some(Box::new(Value::Record(vec![head, *rest]))))),
                    other => other,
                };
                m.store(dest, wrapped)
            }
        }), false))
    }
}
fn call_site(op: &Op, name: &str, args: &[Reg], dest: Option<Reg>) -> Site {
    let direct: Option<(DirectEntry, Reg)> = if dest.is_none() {
        if celc_async_mir::owned::is_direct_send(name) { Some((invoke_send, Reg(0))) }
        else if celc_async_mir::owned::inline_packet4_callee(name) == Some(celc_async_mir::builtins::SLEEP_MS) {
            Some((invoke_sleep_ms, Reg(0)))
        } else if celc_async_mir::owned::inline_proc_callee(name).is_some() {
            Some((invoke_proc_point_unit, Reg(0)))
        } else { None }
    } else if let Some(dest) = dest {
        if celc_async_mir::owned::is_direct_call(name) { Some((invoke_call, dest)) }
        else if celc_async_mir::owned::is_direct_request(name) { Some((invoke_request, dest)) }
        else if celc_async_mir::owned::is_direct_receive(name) { Some((invoke_receive, dest)) }
        else if celc_async_mir::owned::table_point_callee(name).is_some() { Some((invoke_table_point, dest)) }
        else if celc_async_mir::owned::inline_packet4_callee(name).is_some() { Some((invoke_packet4_io, dest)) }
        else if celc_async_mir::owned::inline_proc_callee(name).is_some() { Some((invoke_proc_point, dest)) }
        else if name == celc_mir::nested::CODE_APPLY { Some((invoke_code_apply, dest)) }
        else { None }
    } else { None };
    if let Some((entry, dest)) = direct {
        let name = celc_async_mir::owned::table_point_callee(name)
            .or_else(|| celc_async_mir::owned::inline_packet4_callee(name))
            .or_else(|| celc_async_mir::owned::inline_proc_callee(name))
            .unwrap_or(name);
        let proc_fast_op = crate::owned_async::ProcFastOp::classify(name);
        return Site {
            budget: None,
            reduction: None,
            operation: None,
            action: SiteAction::Direct(Box::new(DirectCall {
                entry, name: name.into(), args: args.into(), dest, proc_fast_op,
            })),
        };
    }
    let name_owned = name.to_owned();
    let args_owned = args.to_owned();
    Site {
        budget: None,
        reduction: None,
        operation: Some(op.clone()),
        action: SiteAction::General(Box::new(move |exec| {
            if let Some(spent) = exec.host.call(&name_owned, &args_owned, dest, exec.budget)? {
                exec.budget = exec.budget.saturating_sub(spent);
                Ok(0)
            } else {
                Ok(SWITCHED)
            }
        })),
    }
}
fn return_site(reply: Option<Reg>, captures: Option<Vec<Reg>>) -> Site {
    Site {
        budget: None,
        reduction: None,
        operation: None,
        action: SiteAction::General(Box::new(move |exec| {
            exec.complete = exec.host.returning(reply, captures.as_deref())?;
            Ok(if exec.complete.is_some() {
                COMPLETE
            } else {
                SWITCHED
            })
        })),
    }
}
type WriteScalar = extern "C" fn(&mut Execution<'_>, usize, u64) -> u32;
extern "C" fn write_scalar<const KIND: u8>(
    exec: &mut Execution<'_>,
    dest: usize,
    bits: u64,
) -> u32 {
    boundary(exec, |exec| {
        let value = match KIND {
            0 => Value::U64(bits),
            1 => Value::I64(bits as i64),
            _ => Value::Bool(bits != 0),
        };
        let m = exec.host.machine();
        m.store(Reg(dest), value)?;
        m.cursor.next_op += 1;
        exec.host.after()?;
        Ok(0)
    })
}
struct IntOp {
    op: Binary,
    signed: bool,
    dest: Reg,
    write: WriteScalar,
}
enum Flow {
    Next(usize),
    Int(IntOp),
    Branch(usize, usize),
    Stop,
}
fn scalar_site(op: &Op, function: &Function) -> Option<(Site, Flow)> {
    let Op::Binary {
        left,
        right,
        dest,
        op: binary,
    } = op
    else {
        return None;
    };
    let signed = match function.kinds[left.0] {
        ValueShape::I64 => true,
        ValueShape::U64 => false,
        _ => return None,
    };
    let write: WriteScalar = match function.kinds[dest.0] {
        ValueShape::I64 => write_scalar::<1>,
        ValueShape::U64 => write_scalar::<0>,
        ValueShape::Bool => write_scalar::<2>,
        _ => return None,
    };
    let (left, right) = (*left, *right);
    let read = |m: &Machine, reg| match m.read_ref(reg)? {
        Value::I64(v) => Ok(*v as u64),
        Value::U64(v) => Ok(*v),
        _ => Err(Fault::InvalidValue("invalid integer operand".into())),
    };
    let action = Box::new(move |exec: &mut Execution<'_>| {
        let m = exec.host.machine();
        exec.left = read(m, left)?;
        exec.right = read(m, right)?;
        Ok(0)
    });
    Some((
        Site {
            budget: None,
            reduction: None,
            operation: Some(op.clone()),
            action: SiteAction::General(action),
        },
        Flow::Int(IntOp {
            op: *binary,
            signed,
            dest: *dest,
            write,
        }),
    ))
}
fn exit_site(exit: &Exit, starts: &[(usize, usize)]) -> (Site, Flow) {
    let (action, flow): (Action, Flow) = match exit {
        Exit::Jump(to) => {
            let to = to.0;
            (
                Box::new(move |exec| {
                    exec.host.machine().jump(to)?;
                    exec.host.after()?;
                    Ok(0)
                }),
                Flow::Next(starts[to].0),
            )
        }
        Exit::Branch { condition, yes, no } => {
            let (condition, yes, no) = (*condition, yes.0, no.0);
            (
                Box::new(move |exec| {
                    let machine = exec.host.machine();
                    let Value::Bool(test) = machine.read(condition)? else {
                        return Err(Fault::InvalidPlan("non-bool branch".into()));
                    };
                    machine.jump(if test { yes } else { no })?;
                    exec.host.after()?;
                    Ok(u32::from(test))
                }),
                Flow::Branch(starts[yes].0, starts[no].0),
            )
        }
        Exit::Return(reg) => return (return_site(Some(*reg), None), Flow::Stop),
        Exit::ReturnUnit => return (return_site(None, None), Flow::Stop),
        Exit::ReturnCaptured { reply, values } => {
            return (return_site(*reply, Some(values.clone())), Flow::Stop);
        }
        Exit::Trap => (Box::new(|_| Err(Fault::ExplicitTrap)), Flow::Stop),
    };
    (
        Site {
            budget: None,
            reduction: None,
            operation: None,
            action: SiteAction::General(action),
        },
        flow,
    )
}
/// This body contains only local branches and absolute host helper addresses.
fn isa(speed: bool) -> Result<Arc<dyn TargetIsa>, String> {
    static ISA: OnceLock<Result<Arc<dyn TargetIsa>, String>> = OnceLock::new();
    static FAST: OnceLock<Result<Arc<dyn TargetIsa>, String>> = OnceLock::new();
    let isa = if speed { &FAST } else { &ISA };
    isa.get_or_init(|| {
        use cranelift_codegen::settings::Configurable;
        let mut settings = settings::builder();
        settings
            .set("use_colocated_libcalls", "false")
            .map_err(|e| e.to_string())?;
        settings
            .set("is_pic", "true")
            .map_err(|e| e.to_string())?;
        if speed {
            settings
                .set("opt_level", "speed")
                .map_err(|e| e.to_string())?;
        }
        cranelift_native::builder()
            .map_err(str::to_owned)?
            .finish(settings::Flags::new(settings))
            .map_err(|e| e.to_string())
    })
    .clone()
}
fn has_cfg_cycle(function: &Function) -> bool {
    let n = function.blocks.len();
    // 0 = unvisited, 1 = on current DFS stack, 2 = done
    let mut state = vec![0u8; n];
    let mut stack: Vec<(usize, bool)> = Vec::with_capacity(n);
    for start in 0..n {
        if state[start] != 0 { continue; }
        stack.push((start, false));
        while let Some((b, leaving)) = stack.pop() {
            if leaving {
                state[b] = 2;
                continue;
            }
            if state[b] == 2 { continue; }
            if state[b] == 1 { return true; }
            state[b] = 1;
            stack.push((b, true));
            match function.blocks[b].exit {
                Some(Exit::Jump(t)) => {
                    if state[t.0] == 1 { return true; }
                    if state[t.0] == 0 { stack.push((t.0, false)); }
                }
                Some(Exit::Branch { yes, no, .. }) => {
                    for t in [yes.0, no.0] {
                        if state[t] == 1 { return true; }
                        if state[t] == 0 { stack.push((t, false)); }
                    }
                }
                _ => {}
            }
        }
    }
    false
}

fn run_interpreted(sites: &[Site], flows: &[Flow], exec: &mut Execution<'_>, mut index: usize) -> u32 {
    loop {
        let Some(site) = sites.get(index) else {
            return u32::MAX;
        };
        if site.direct() || site.reduction.is_none_or(crate::jit_fuel::Reduction::needs_budget) {
            if exec.budget == 0 {
                return YIELDED;
            }
        } else if exec.step_mode != 0 && exec.budget == 0 {
            return YIELDED;
        }
        let result = match &site.action {
            SiteAction::General(_) => invoke(exec, site),
            SiteAction::Direct(call) => (call.entry)(exec, call.as_ref()),
        };
        match flows[index] {
            Flow::Next(next) => {
                if result != 0 {
                    return result;
                }
                index = next;
            }
            Flow::Branch(yes, no) => {
                if result == u32::MAX {
                    return result;
                }
                index = if result != 0 { yes } else { no };
            }
            Flow::Stop => return result,
            Flow::Int(_) => unreachable!("acyclic interpreted body skips Flow::Int"),
        }
    }
}

pub(crate) struct Body {
    pub(crate) ordinary: bool,
    pub(crate) has_proc_points: bool,
    pub(crate) scalar: Option<scalar::Kernel>,
    _code: CodeMemory,
    _sites: Box<[Site]>,
    flows: Box<[Flow]>,
    /// Entry label and number of simultaneous Phi assignments in each block.
    starts: Vec<(usize, usize)>,
    entry: Option<Entry>,
}
// All machine code and site data are immutable after publication. Execution
// contexts belong to individual invocations; a borrow pins their code pages.
unsafe impl Send for Body {}
unsafe impl Sync for Body {}
impl Body {
    pub(crate) fn compile_with_plan(
        function: &Function,
        plan: Option<&VectorPlan>,
    ) -> Result<Self, String> {
        Self::compile(function, plan, false, None)
    }
    pub(crate) fn compile_with_plan_one_shot(
        function: &Function,
        plan: Option<&VectorPlan>,
    ) -> Result<Self, String> {
        Self::compile_with_mode(function, plan, false, None, true)
    }
    #[inline]
    pub(crate) fn has_jit(&self) -> bool {
        self.entry.is_some()
    }
    fn compile(
        function: &Function,
        plan: Option<&VectorPlan>,
        actor: bool,
        helpers: Option<&HashMap<String, Arc<Function>>>,
    ) -> Result<Self, String> {
        Self::compile_with_mode(function, plan, actor, helpers, false)
    }
    fn compile_with_mode(
        function: &Function,
        plan: Option<&VectorPlan>,
        actor: bool,
        helpers: Option<&HashMap<String, Arc<Function>>>,
        one_shot: bool,
    ) -> Result<Self, String> {
        let mut count = 0usize;
        let starts: Vec<_> = function
            .blocks
            .iter()
            .map(|block| {
                let phis = block
                    .operations
                    .iter()
                    .take_while(|op| matches!(op, Op::Phi { .. }))
                    .count();
                let start = count;
                count += 2 + block.operations.len() - phis;
                (start, phis)
            })
            .collect();
        if count == 0 || count > u32::MAX as usize {
            return Err("invalid native resume table size".into());
        }
        let reductions = crate::jit_fuel::ordinary(function)
            .then(|| crate::jit_fuel::Schedule::new(function, true).costs);
        let has_cycle = has_cfg_cycle(function);
        let scalar_plan = if one_shot && !has_cycle {
            None
        } else {
            reductions
                .as_deref()
                .and_then(|costs| scalar::Plan::prepare(function, costs, helpers, plan))
        };
        let use_jit = scalar_plan.is_some() || has_cycle;
        let mut sites = Vec::with_capacity(count);
        let mut flows = Vec::with_capacity(count);
        for (block_id, block) in function.blocks.iter().enumerate() {
            flows.push(Flow::Next(sites.len() + 1));
            sites.push(entry_site(block_id, block, plan)?);
            for (index, op) in block.operations.iter().enumerate().skip(starts[block_id].1) {
                if use_jit {
                    if let Some((site, flow)) = scalar_site(op, function) {
                        sites.push(site);
                        flows.push(flow);
                        continue;
                    }
                }
                if let Some(site) = actor.then(|| value_builtin_site(op, function)).flatten()
                    .or_else(|| actor.then(|| heap_codec_site(op, function, plan, block_id, index)).flatten())
                    .or_else(|| heap_adapter_site(op, function, plan, helpers, block_id, index))
                    .or_else(|| std_list_site(op, function, plan, helpers, block_id, index))
                {
                    flows.push(Flow::Next(sites.len() + 1));
                    sites.push(site);
                    continue;
                }
                let (site, flow) = match op {
                    Op::Call { dest, name, args } => {
                        (call_site(op, name, args, Some(*dest)), Flow::Next(sites.len() + 1))
                    }
                    Op::CallUnit { name, args } => {
                        (call_site(op, name, args, None), Flow::Next(sites.len() + 1))
                    }
                    _ => {
                        let moved = plan.is_some_and(|plan| {
                            plan.moves_update_source(block_id, index)
                                || matches!(op, Op::VecPush { .. })
                                    && plan.moves_push_source(block_id, index)
                        });
                        let mut primitive = Machine::bind_primitive(op.clone(), moved)
                            .ok_or_else(|| format!("invalid Phi at {block_id}/{index}"))?;
                        if !function.recoverable && index + 1 == block.operations.len() {
                            if let Op::Record { dest, fields } = op {
                                if matches!(block.exit,Some(Exit::Return(r)) if r==*dest) {
                                    let (dest, fields) = (*dest, fields.clone());
                                    let ordinary = primitive;
                                    primitive = Box::new(move |machine| {
                                        // Managed async frames can transfer packet fields. Shell
                                        // frames retain bindings through the return checkpoint.
                                        if machine.memory.is_some() {
                                            machine.record_return(dest, &fields)
                                        } else {
                                            ordinary(machine)
                                        }
                                    });
                                }
                            }
                        }
                        (runtime_op(op, primitive, actor), Flow::Next(sites.len() + 1))
                    }
                };
                sites.push(site);
                flows.push(flow);
            }
            let (site, flow) = exit_site(
                block.exit.as_ref().ok_or("unterminated native block")?,
                &starts,
            );
            sites.push(site);
            flows.push(flow);
            if let Some(costs) = &reductions {
                use crate::jit_fuel::{fixed_instruction, ExtraCost, Reduction};
                let (start, phis) = starts[block_id];
                sites[start].reduction = Some(Reduction {
                    base: costs[block_id],
                    extra: if block.operations[..phis].iter().any(|op| !fixed_instruction(function, op)) {
                        ExtraCost::Operands
                    } else {
                        ExtraCost::None
                    },
                });
                for (offset, (site, op)) in sites[start + 1..].iter_mut().zip(&block.operations[phis..]).enumerate() {
                    site.reduction = Some(if actor && matches!(op, Op::WithIndex { .. })
                        && plan.is_some_and(|p| p.moves_update_source(block_id, phis + offset))
                    {
                        Reduction::owned_update(function, op)
                    } else {
                        Reduction { base: 0, extra: ExtraCost::for_operation(function, op, actor) }
                    });
                }
                sites.last_mut().unwrap().reduction = Some(Reduction { base: 0, extra: ExtraCost::None });
            }
        }
        if actor {
            for site in &mut sites {
                if !site.direct() {
                    site.budget = site.reduction.and_then(|r| PlannedBudget::prepare(function, site.operation.as_ref(), r));
                }
            }
        }
        let sites = sites.into_boxed_slice();
        let has_proc_points = sites.iter().any(|site| {
            matches!(
                &site.action,
                SiteAction::Direct(dc)
                    if !matches!(dc.proc_fast_op, crate::owned_async::ProcFastOp::Other)
                        || celc_async_mir::owned::inline_proc_callee(&dc.name).is_some()
            )
        });
        if !use_jit {
            return Ok(Self {
                ordinary: reductions.is_some(),
                has_proc_points,
                scalar: None,
                _code: CodeMemory(None),
                _sites: sites,
                flows: flows.into_boxed_slice(),
                starts,
                entry: None,
            });
        }
        // Share one JITModule (and one executable page finalization) between the
        // generic resumable body and the optimized scalar loop kernel.
        let builder = JITBuilder::with_isa(
            isa(scalar_plan.is_some())?,
            cranelift_module::default_libcall_names(),
        );
        let mut code = CodeMemory(Some(JITModule::new(builder)));
        let module = code.0.as_mut().unwrap();
        let ptr = module.target_config().pointer_type();
        let mut sig = module.make_signature();
        sig.params
            .extend([AbiParam::new(ptr), AbiParam::new(types::I32)]);
        sig.returns.push(AbiParam::new(types::I32));
        let id = module
            .declare_function("cel_resume", Linkage::Local, &sig)
            .map_err(|e| e.to_string())?;
        let mut cx = module.make_context();
        cx.func.signature = sig;
        let mut helper_sig = module.make_signature();
        helper_sig
            .params
            .extend([AbiParam::new(ptr), AbiParam::new(ptr)]);
        helper_sig.returns.push(AbiParam::new(types::I32));
        let mut bc = FunctionBuilderContext::new();
        let mut b = FunctionBuilder::new(&mut cx.func, &mut bc);
        let helper = b.import_signature(helper_sig.clone());
        helper_sig.params.push(AbiParam::new(types::I64));
        let write_sig = b.import_signature(helper_sig);
        let entry = b.create_block();
        b.append_block_params_for_function_params(entry);
        b.switch_to_block(entry);
        let exec = b.block_params(entry)[0];
        let pc = b.block_params(entry)[1];
        let step_mode = b.ins().load(
            types::I8,
            MemFlags::trusted(),
            exec,
            std::mem::offset_of!(Execution<'_>, step_mode) as i32,
        );
        let scalar_handoff = b.ins().load(
            types::I8,
            MemFlags::trusted(),
            exec,
            std::mem::offset_of!(Execution<'_>, scalar_handoff) as i32,
        );
        // Only an eligible cursor can hand off. Pending request and receive
        // callbacks return AWAIT to `done` before reaching the next label.
        let mut handoff_sites = vec![false; count];
        if let Some(plan) = &scalar_plan {
            for (block_id, block) in function.blocks.iter().enumerate() {
                let (start, phis) = starts[block_id];
                handoff_sites[start] = plan.can_resume(block_id, None);
                for op in phis..=block.operations.len() {
                    handoff_sites[start + 1 + op - phis] = plan.can_resume(block_id, Some(op));
                }
            }
        }
        let addr = b.ins().iconst(ptr, invoke as *const () as usize as i64);
        let labels: Vec<_> = (0..count).map(|_| b.create_block()).collect();
        let done = b.create_block();
        b.append_block_param(done, types::I32);
        let yielded = b.create_block();
        let invalid = b.create_block();
        let arithmetic = b.create_block();
        b.append_block_param(arithmetic, types::I8);
        let mut resume = Switch::new();
        for (index, &label) in labels.iter().enumerate() {
            resume.set_entry(index as u128, label);
        }
        resume.emit(&mut b, pc, invalid);
        for (index, (site, flow)) in sites.iter().zip(&flows).enumerate() {
            b.switch_to_block(labels[index]);
            if handoff_sites[index] {
                use cranelift_codegen::ir::condcodes::IntCC;
                // The initial site must execute (or reach a real budget
                // boundary). A later eligible label can hand control back
                // to Scalar without charging a fake reduction or clipping
                // the caller's quantum. At zero credit, continue through
                // free sites exactly as the ordinary body would.
                let progressed = b.ins().icmp_imm(IntCC::NotEqual, pc, index as i64);
                let credit = b.ins().load(types::I32, MemFlags::trusted(), exec, 0);
                let funded = b.ins().icmp_imm(IntCC::NotEqual, credit, 0);
                let handoff = b.ins().band(scalar_handoff, progressed);
                let handoff = b.ins().band(handoff, funded);
                let work = b.create_block();
                b.ins().brif(handoff, yielded, &[], work, &[]);
                b.switch_to_block(work);
            }
            if site.direct() || site.reduction.is_none_or(crate::jit_fuel::Reduction::needs_budget) {
                let remaining = b.ins().load(types::I32, MemFlags::trusted(), exec, 0);
                let work = b.create_block();
                b.ins().brif(remaining, work, &[], yielded, &[]);
                b.switch_to_block(work);
            } else {
                let remaining = b.ins().load(types::I32, MemFlags::trusted(), exec, 0);
                let exhausted = b.ins().icmp_imm(
                    cranelift_codegen::ir::condcodes::IntCC::Equal,
                    remaining,
                    0,
                );
                let stop_here = b.ins().band(step_mode, exhausted);
                let work = b.create_block();
                b.ins().brif(stop_here, yielded, &[], work, &[]);
                b.switch_to_block(work);
            }
            let (callback, metadata) = match &site.action {
                SiteAction::General(_) => (addr, site as *const Site as usize as i64),
                SiteAction::Direct(call) => (
                    b.ins().iconst(ptr, call.entry as *const () as usize as i64),
                    call.as_ref() as *const DirectCall as usize as i64,
                ),
            };
            let site_addr = b.ins().iconst(ptr, metadata);
            let call = b.ins().call_indirect(helper, callback, &[exec, site_addr]);
            let result = b.inst_results(call)[0];
            match flow {
                Flow::Next(next) => {
                    b.ins()
                        .brif(result, done, &[result], labels[*next], &[]);
                }
                Flow::Int(int) => {
                    let calc = b.create_block();
                    b.ins().brif(result, done, &[result], calc, &[]);
                    b.switch_to_block(calc);
                    let lhs = b.ins().load(
                        types::I64,
                        MemFlags::trusted(),
                        exec,
                        std::mem::offset_of!(Execution<'_>, left) as i32,
                    );
                    let rhs = b.ins().load(
                        types::I64,
                        MemFlags::trusted(),
                        exec,
                        std::mem::offset_of!(Execution<'_>, right) as i32,
                    );
                    let bits = crate::cranelift_jit::lower_int_binary(
                        &mut b, int.op, int.signed, lhs, rhs, None, arithmetic,
                    )?;
                    let bits = if b.func.dfg.value_type(bits) == types::I64 {
                        bits
                    } else {
                        b.ins().uextend(types::I64, bits)
                    };
                    let target = b.ins().iconst(ptr, int.write as usize as i64);
                    let dest = b.ins().iconst(ptr, int.dest.0 as i64);
                    let call = b
                        .ins()
                        .call_indirect(write_sig, target, &[exec, dest, bits]);
                    let result = b.inst_results(call)[0];
                    b.ins()
                        .brif(result, done, &[result], labels[index + 1], &[]);
                }
                Flow::Branch(yes, no) => {
                    let valid = b.create_block();
                    let error = b.ins().icmp_imm(
                        cranelift_codegen::ir::condcodes::IntCC::Equal,
                        result,
                        -1,
                    );
                    b.ins().brif(error, done, &[result], valid, &[]);
                    b.switch_to_block(valid);
                    b.ins().brif(result, labels[*yes], &[], labels[*no], &[]);
                }
                Flow::Stop => {
                    b.ins().jump(done, &[result]);
                }
            }
        }
        b.switch_to_block(arithmetic);
        let value = b.ins().iconst(types::I32, i64::from(ARITHMETIC));
        b.ins().return_(&[value]);
        b.switch_to_block(yielded);
        let value = b.ins().iconst(types::I32, i64::from(YIELDED));
        b.ins().return_(&[value]);
        b.switch_to_block(invalid);
        let value = b.ins().iconst(types::I32, -1);
        b.ins().return_(&[value]);
        b.switch_to_block(done);
        let value = b.block_params(done)[0];
        b.ins().return_(&[value]);
        b.seal_all_blocks();
        b.finalize();
        module
            .define_function(id, &mut cx)
            .map_err(|e| format!("compile resumable {}: {e}", function.name))?;
        let scalar_id = if let Some(plan) = &scalar_plan {
            Some(plan.define(module, function, reductions.as_deref().unwrap())?)
        } else {
            None
        };
        module.finalize_definitions().map_err(|e| e.to_string())?;
        let entry =
            unsafe { std::mem::transmute::<*const u8, Entry>(module.get_finalized_function(id)) };
        let scalar = match (scalar_plan, scalar_id) {
            (Some(plan), Some(sid)) => Some(plan.finish(module, sid)),
            _ => None,
        };
        Ok(Self {
            ordinary: reductions.is_some(),
            has_proc_points,
            scalar,
            _code: code,
            _sites: sites,
            flows: Box::new([]),
            starts,
            entry: Some(entry),
        })
    }
    #[cfg(test)]
    pub(crate) fn has_scalar_kernel(&self) -> bool {
        self.scalar.is_some()
    }
    pub(crate) fn yields_at(&self, cursor: crate::Cursor) -> bool {
        let Some(&(start, phis)) = self.starts.get(cursor.block) else {
            return true;
        };
        let index = if cursor.entered {
            let Some(op) = cursor.next_op.checked_sub(phis) else {
                return true;
            };
            start + 1 + op
        } else {
            start
        };
        self._sites
            .get(index)
            .is_none_or(|site| site.direct() || site.reduction.is_none_or(crate::jit_fuel::Reduction::needs_budget))
    }
    pub(crate) fn run(&self, host: &mut impl Host, budget: &mut u32) -> Result<Stop, Fault> {
        self.run_inner(host, budget, false)
    }
    pub(crate) fn run_scalar_fallback(&self, host: &mut impl Host, budget: &mut u32) -> Result<Stop, Fault> {
        self.run_inner(host, budget, true)
    }
    fn run_inner(&self, host: &mut impl Host, budget: &mut u32, scalar_handoff: bool) -> Result<Stop, Fault> {
        let cursor = host.machine().cursor;
        let &(start, phis) = self
            .starts
            .get(cursor.block)
            .ok_or_else(|| Fault::InvalidPlan("native resume block out of bounds".into()))?;
        let index = if cursor.entered {
            let op = cursor
                .next_op
                .checked_sub(phis)
                .ok_or_else(|| Fault::InvalidPlan("native cursor inside Phi batch".into()))?;
            let end = self
                .starts
                .get(cursor.block + 1)
                .map_or(self._sites.len(), |s| s.0);
            start
                .checked_add(1)
                .and_then(|n| n.checked_add(op))
                .filter(|&n| n < end)
                .ok_or_else(|| {
                    Fault::InvalidPlan("native resume instruction out of bounds".into())
                })?
        } else {
            start
        };
        let mut exec = Execution {
            budget: *budget,
            step_mode: u8::from(host.check_every_site()),
            scalar_handoff: u8::from(scalar_handoff),
            left: 0,
            right: 0,
            host,
            error: None,
            complete: None,
        };
        let code = match self.entry {
            Some(entry) => unsafe { entry(&mut exec, index as u32) },
            None => run_interpreted(&self._sites, &self.flows, &mut exec, index),
        };
        *budget = exec.budget;
        match code {
            YIELDED => Ok(Stop::Yielded),
            SWITCHED => Ok(Stop::Switched),
            AWAIT => Ok(Stop::Await),
            ARITHMETIC => Err(Fault::Arithmetic),
            COMPLETE => exec
                .complete
                .map(Stop::Complete)
                .ok_or_else(|| Fault::InvalidPlan("missing native return".into())),
            _ => Err(exec
                .error
                .unwrap_or_else(|| Fault::InvalidPlan("invalid native resume result".into()))),
        }
    }
}

/// Each prepared segment owns its cache. A code replacement installs a fresh
/// cache; active frames keep their version alive until return.
type BodySlot = Arc<OnceLock<Result<Arc<Body>, String>>>;

#[derive(Default)]
pub(crate) struct Cache {
    bodies: std::sync::Mutex<HashMap<String, BodySlot>>,
    one_shot: bool,
}
impl Cache {
    pub(crate) fn with_segments(_names: impl IntoIterator<Item=String>) -> Self {
        Self::default()
    }
    pub(crate) fn with_segments_one_shot(_names: impl IntoIterator<Item=String>, one_shot: bool) -> Self {
        Self { bodies: std::sync::Mutex::new(HashMap::new()), one_shot }
    }
    pub(crate) fn get(&self, function: &Function, plan: Option<&VectorPlan>) -> Result<Arc<Body>, Fault> {
        self.get_with_helpers(function, plan, None)
    }
    pub(crate) fn get_with_helpers(
        &self,
        function: &Function,
        plan: Option<&VectorPlan>,
        helpers: Option<&HashMap<String, Arc<Function>>>,
    ) -> Result<Arc<Body>, Fault> {
        let slot = super::lock(&self.bodies)
            .entry(function.name.clone())
            .or_default()
            .clone();
        slot.get_or_init(|| Body::compile_with_mode(function, plan, true, helpers, self.one_shot).map(Arc::new))
            .clone()
            .map_err(Fault::InvalidPlan)
    }
    pub(crate) fn is_compiled(&self) -> bool {
        super::lock(&self.bodies)
            .values()
            .any(|slot| slot.get().is_some_and(Result::is_ok))
    }
}

pub(super) struct MachineHost<'a> {
    pub(super) machine: &'a mut Machine,
    pub(super) cancel: Option<&'a std::sync::atomic::AtomicBool>,
}
impl Host for MachineHost<'_> {
    fn machine(&mut self) -> &mut Machine {
        self.machine
    }
    fn check_every_site(&self) -> bool {
        true
    }
    fn before(&mut self, _op: Option<&Op>, _reduction: Option<crate::jit_fuel::Reduction>) -> Result<u32, Fault> {
        if self
            .cancel
            .is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Acquire))
        {
            Err(Fault::Cancelled)
        } else {
            Ok(1)
        }
    }
    fn after(&mut self) -> Result<(), Fault> {
        Ok(())
    }
}
impl Machine {
    /// Move the code pin out while the host mutates the frame. Restoring the
    /// pair at a yield avoids touching a shared refcount on every time slice.
    pub(super) fn take_jit_body(&mut self) -> Result<(Arc<Function>, Arc<Body>), Fault> {
        if let Some(pin) = self.active_body.take() {
            if Arc::ptr_eq(&pin.0, &self.function) {
                return Ok(pin);
            }
        }
        let slot = self.calls.as_ref().map(|calls| calls.body_slot());
        if let Some(body) = slot.and_then(OnceLock::get) {
            return Ok((Arc::clone(&self.function), Arc::clone(body)));
        }
        let cache = self.jit.get_or_insert_with(Arc::default);
        let body = cache.get_with_helpers(&self.function, self.vectors.as_deref(), self.calls.as_ref().map(|c| c.functions.as_ref()))?;
        if let Some(slot) = slot { let _ = slot.set(Arc::clone(&body)); }
        Ok((self.function.clone(), body))
    }

}
