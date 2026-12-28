//! Resumable word-register loops for Actor frames. Initialized scalar slots
//! have a fixed memory cost. Each native instruction preserves the exact
//! continuation and metering boundary, including a yield in the middle of a loop.
use crate::{
    Cursor, Fault, Machine,
    eval::Stats,
    owned_async::{Error, Options},
};
use cranelift_codegen::ir::condcodes::{FloatCC, IntCC};
use cranelift_codegen::ir::{AbiParam, Block, InstBuilder, MemFlags, Type, Value as V, types};
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext, Switch, Variable};
use cranelift_jit::JITModule;
use cranelift_module::{FuncId, Linkage, Module};
use std::sync::Arc;
use celc_mir::nested::{Binary, Exit, Function, Op, Reg, Unary, defined_register_iter, operand_iter};
use celc_mir::sum_layout::{FloatKind, FloatValue, SumVariant, Value, ValueShape};
use celc_parser::bitwise::Bitwise;
use celc_parser::narrow::NarrowInt;
mod aggregate;
mod batch;
mod funded;
mod leaf;
mod lookup;
mod update;
mod transfer;
mod record;
use update::Update;
use std::collections::HashMap;
use batch::{BatchCost, BatchEmitter, Cache, Charge, RegisterFile};

const READY: u32 = 0;
const REBASE: u32 = 3; // A committed vector update requires fresh views.
const ARITHMETIC: u32 = 1;
const CONTROL: u32 = 2;
type Entry = unsafe extern "C" fn(&mut Window<'_>, u32) -> u32;

extern "C" fn scalar_frem_f32(a: f32, b: f32) -> f32 {
    a % b
}

extern "C" fn scalar_frem_f64(a: f64, b: f64) -> f64 {
    a % b
}

#[repr(C)]
#[derive(Clone, Copy)]
union ReadView {
    buffer: BufferView,
    sum: WordSum,
}
#[repr(C)]
#[derive(Clone, Copy)]
struct BufferView {
    ptr: *const u8,
    len: u64,
}
#[repr(C)]
#[derive(Clone, Copy)]
struct WordSum {
    tag: u64,
    bits: u64,
}
impl ReadView {
    const fn buffer(ptr: *const u8, len: u64) -> Self { Self { buffer: BufferView { ptr, len } } }
    const EMPTY: Self = Self::buffer(std::ptr::null(), 0);
}

#[derive(Clone, Copy, PartialEq)]
enum ViewKind {
    LenOnly,
    WordResult,
    WordOption(bool),
    Binary,
    ScalarSeq(Payload),
    RecordSeq,
    RecordTarget(usize),
    FlatRecord { width: usize, capacity: usize },
    RecordFields,
    Capacity,
    Test(SumVariant),
    Extract(SumVariant, Payload),
}

#[derive(Clone, Copy, PartialEq)]
struct ViewSpec {
    reg: Reg,
    kind: ViewKind,
}

#[cfg(test)]
extern "C" fn test_record_index_hit() {
    test_counters::INDEX_EXECUTIONS.set(test_counters::INDEX_EXECUTIONS.get() + 1);
}

#[cfg(test)]
extern "C" fn record_read() { test_counters::READS.set(test_counters::READS.get() + 1); }
#[cfg(test)]
fn count_hit(b: &mut FunctionBuilder, ctx: &EmitCtx, callback: extern "C" fn()) {
    let target = b.ins().iconst(ctx.ptr, callback as *const () as usize as i64);
    b.ins().call_indirect(ctx.index_hit_sig, target, &[]);
}

#[derive(Clone, Copy)]
pub(super) struct EmitCtx<'a> {
    pub(super) ptr: Type,
    pub(super) views: V,
    words: V,
    live_reads: &'a [bool],
    map_len_sig: cranelift_codegen::ir::SigRef,
    indexed_sig: cranelift_codegen::ir::SigRef,
    specs: &'a [ViewSpec],
    record_sig: cranelift_codegen::ir::SigRef,
    leaf_sig: cranelift_codegen::ir::SigRef,
    transfer_sig: cranelift_codegen::ir::SigRef,
    lookup_sig: cranelift_codegen::ir::SigRef,
    pub(super) frem_f32_sig: cranelift_codegen::ir::SigRef,
    pub(super) frem_f64_sig: cranelift_codegen::ir::SigRef,
    #[cfg(test)]
    pub(super) index_hit_sig: cranelift_codegen::ir::SigRef,
}

pub(super) enum OpFault {
    Arithmetic(Block),
    SideExit(Block),
}

#[repr(C)]
struct Window<'a> {
    registers: *mut Option<Value>,
    sequence_proofs: &'a mut [Option<Payload>],
    present: *const u64,
    views: *mut ReadView,
    views_present: u64,
    cancel: *const bool,
    shared_failed: *const bool,
    remaining: u64,
    quantum: u32,
    block: u32,
    next_op: u32,
    prev: u32,
    entered: u32,
    touched: u32,
    checked: u32,
    bulk: u8,
    stable: u8,
    base_bytes: usize,
    past_peak: usize,
    had_leaf: bool,
    invalidated_views: u64,
    costs: *mut usize,
    slots: usize,
    live_bytes: usize,
    input_peak: usize,
    leaf_room: u64,
    dirty_sums: u64,
    leaf_peak: u64,
    options: &'a Options,
    send_host: Option<&'a dyn crate::owned_async::DirectSendHost>,
    error: Option<Error>,
}
impl Window<'_> {
    fn fits_live(&self, live: usize) -> bool {
        self.base_bytes - self.live_bytes + 5 * live <= self.options.max_memory_bytes
    }

    // Commit the instruction's preflight peak against its original live set.
    // Later instructions and child calls must use the new base and headroom.
    fn update_live(&mut self, live: usize, inputs: usize) {
        self.input_peak = self.input_peak.max(inputs);
        if live != self.live_bytes {
            self.finish_epoch();
            self.base_bytes = self.base_bytes - self.live_bytes + live;
            self.live_bytes = live;
            self.past_peak = self.past_peak.max(self.base_bytes);
            if self.leaf_room != 0 {
                self.leaf_room = (self.options.max_memory_bytes - self.base_bytes) as u64;
            }
        }
    }
    /// Flush relative high-water marks before changing the live register size.
    /// Both child-frame peaks and full-frame checkpoints use the old base.
    fn finish_epoch(&mut self) {
        let inputs = match self.touched {
            3 => self.live_bytes,
            n => n as usize * size_of::<Value>(),
        }.max(self.input_peak);
        if inputs != 0 || self.leaf_peak != 0 {
            self.past_peak = self.past_peak.max(self.base_bytes + (4 * inputs).max(self.leaf_peak as usize));
        }
        self.had_leaf |= self.leaf_peak != 0;
        self.leaf_peak = 0;
        self.input_peak = 0;
        self.touched = 0;
    }
}
struct DirectSendSite {
    name: Box<str>,
    args: Box<[Reg]>,
    move_mask: u64,
}

extern "C" fn deliver_scalar_send(state: &mut Window<'_>, site: &DirectSendSite) -> u32 {
    let result = super::catch_native_fault(|| {
        // The window owns the register file until its native code returns.
        // Scalar producers store each value before reaching this effect.
        let registers = unsafe { std::slice::from_raw_parts_mut(state.registers, state.slots) };
        if site.move_mask == 0 {
            return crate::owned_async::send_from_registers(state.send_host, &site.name, &site.args, state.options, |reg| {
                registers.get(reg.0).and_then(Option::as_ref).ok_or_else(|| crate::unavailable_register(reg))
            });
        }
        let host = state.send_host.ok_or_else(|| Fault::InvalidValue("local Actor driver is not attached".into()))?;
        let Some((&receiver, payload)) = site.args.split_first() else {
            return Err(Fault::InvalidValue("send needs ActorRef".into()));
        };
        let (domain, slot) = {
            let Some(Value::Record(receiver)) = registers.get(receiver.0).and_then(Option::as_ref) else {
                return Err(Fault::InvalidValue("send needs ActorRef".into()));
            };
            let [Value::U64(domain), Value::U64(slot)] = receiver.as_slice() else {
                return Err(Fault::InvalidValue("invalid send ActorRef".into()));
            };
            (*domain, *slot)
        };
        if let Some(scalars) = crate::owned_async::InlineScalars::from_registers(payload, &|reg| {
            registers.get(reg.0).and_then(Option::as_ref).ok_or_else(|| crate::unavailable_register(reg))
        })? {
            if host.send_inline_scalars(&site.name, domain, slot, scalars, state.options)? {
                return Ok(());
            }
        }
        let costs = unsafe { std::slice::from_raw_parts_mut(state.costs, state.slots) };
        let mut take_or_clone = |arg_idx: usize, reg: Reg| -> Result<Value, Fault> {
            if arg_idx < 64 && (site.move_mask & (1u64 << arg_idx)) != 0 {
                let value = registers.get_mut(reg.0).and_then(Option::take).ok_or_else(|| crate::unavailable_register(reg))?;
                let cost = costs[reg.0];
                if cost != 0 {
                    state.finish_epoch();
                    state.live_bytes = state.live_bytes.saturating_sub(cost);
                    state.base_bytes = state.base_bytes.saturating_sub(cost);
                    costs[reg.0] = 0;
                }
                Ok(value)
            } else {
                registers.get(reg.0).and_then(Option::as_ref).cloned().ok_or_else(|| crate::unavailable_register(reg))
            }
        };
        let payload = match payload {
            [] => crate::owned_async::DirectArgs::Empty,
            [reg] => crate::owned_async::DirectArgs::One(take_or_clone(1, *reg)?),
            many => {
                let mut values = Vec::with_capacity(many.len());
                for (i, &reg) in many.iter().enumerate() {
                    values.push(take_or_clone(i + 1, reg)?);
                }
                crate::owned_async::DirectArgs::Many(values)
            }
        };
        host.send_inline(&site.name, domain, slot, payload, state.options)
    });
    #[cfg(test)] test_counters::INLINE_SENDS.set(test_counters::INLINE_SENDS.get() + 1);
    match result {
        Ok(()) => 0,
        Err(fault) => {
            state.error = Some(Error::Machine(fault));
            1
        }
    }
}

extern "C" fn check_policy(state: &mut Window<'_>, _remaining: u64, _work: u64) -> u32 {
    #[cfg(test)] test_counters::POLICY_CALLS.set(test_counters::POLICY_CALLS.get() + 1);
    if let Err(error) = crate::owned_async::control(state.options) {
        state.error = Some(error);
        1
    } else {
        0
    }
}
#[cfg(test)]
pub(crate) mod test_counters {
    use std::cell::Cell;
    thread_local! {
        pub(crate) static READS: Cell<u64> = const { Cell::new(0) };
        pub(crate) static RECORD_BUILDS: Cell<u64> = const { Cell::new(0) };
        pub(crate) static INSERTS: Cell<u64> = const { Cell::new(0) };
        pub(crate) static LOOKUPS: Cell<u64> = const { Cell::new(0) };
        pub(crate) static OPTION_LEAVES: Cell<u64> = const { Cell::new(0) };
        pub(crate) static OPTION_WRITES: Cell<u64> = const { Cell::new(0) };
        pub(crate) static MAX_VIEWS: Cell<usize> = const { Cell::new(0) };
        pub(crate) static VIEW_ALLOCS: Cell<usize> = const { Cell::new(0) };
        pub(crate) static REBASES: Cell<u64> = const { Cell::new(0) };
        pub(crate) static MAP_INSERTS: Cell<u64> = const { Cell::new(0) };
        pub(crate) static MAP_OVERWRITES: Cell<u64> = const { Cell::new(0) };
        pub(crate) static MAP_REMOVES: Cell<u64> = const { Cell::new(0) };
        pub(crate) static MAP_LENGTHS: Cell<u64> = const { Cell::new(0) };
        pub(crate) static REMOVE_OPTIONS: Cell<u64> = const { Cell::new(0) };
        pub(crate) static RECORD_PUSHES: Cell<u64> = const { Cell::new(0) };
        pub(crate) static ROWS: Cell<u64> = const { Cell::new(0) };
        pub(crate) static MANAGED_UPDATES: Cell<u64> = const { Cell::new(0) };
        pub(crate) static UPDATES: Cell<u64> = const { Cell::new(0) };
        pub(crate) static RESULT_WRITEBACKS: Cell<u64> = const { Cell::new(0) };
        pub(crate) static RESULT_PRODUCERS: Cell<u64> = const { Cell::new(0) };
        pub(crate) static RESULT_CONSUMERS: Cell<u64> = const { Cell::new(0) };
        pub(crate) static LEAVES: Cell<u64> = const { Cell::new(0) };
        pub(crate) static POLICY_CALLS: Cell<u64> = const { Cell::new(0) };
        pub(crate) static SEND_BLOCKS: Cell<u64> = const { Cell::new(0) };
        pub(crate) static INLINE_SENDS: Cell<u64> = const { Cell::new(0) };
        pub(super) static SEQ_ELEM_CHECKS: Cell<u64> = const { Cell::new(0) };
        pub(crate) static SEQ_SCANS: Cell<u64> = const { Cell::new(0) };
        pub(super) static INDEX_EXECUTIONS: Cell<u64> = const { Cell::new(0) };
    }
    pub(crate) fn reset() {
        READS.set(0);
        ROWS.set(0);
        RECORD_BUILDS.set(0);
        RECORD_PUSHES.set(0);
        MAX_VIEWS.set(0);
        VIEW_ALLOCS.set(0);
        REBASES.set(0);
        MAP_INSERTS.set(0);
        MAP_OVERWRITES.set(0);
        MAP_REMOVES.set(0);
        MAP_LENGTHS.set(0);
        REMOVE_OPTIONS.set(0);
        INSERTS.set(0);
        LOOKUPS.set(0);
        OPTION_LEAVES.set(0);
        OPTION_WRITES.set(0);
        MANAGED_UPDATES.set(0);
        UPDATES.set(0);
        LEAVES.set(0);
        POLICY_CALLS.set(0);
        SEND_BLOCKS.set(0);
        INLINE_SENDS.set(0);
        RESULT_PRODUCERS.set(0);
        RESULT_WRITEBACKS.set(0);
        RESULT_CONSUMERS.set(0);
        SEQ_ELEM_CHECKS.set(0);
        SEQ_SCANS.set(0);
        INDEX_EXECUTIONS.set(0);
    }
    pub(crate) fn seq_elem_checks() -> u64 { SEQ_ELEM_CHECKS.get() }
    pub(crate) fn index_executions() -> u64 { INDEX_EXECUTIONS.get() }
}

struct LoopBlock {
    required: Vec<(usize, u64)>,
    required_views: u64,
    entry_needs_credit: bool,
    entry_cost: crate::jit_fuel::Reduction,
    precise: bool,
    managed_sites: Vec<usize>,
    moves: Vec<(usize, transfer::Transfer)>,
    reachable_views: u64,
    view_phi_preds: Option<Vec<usize>>,
    phi_inputs: Vec<(usize, Vec<(usize, u64)>)>,
    phis: usize,
    entry: u32,
}
impl LoopBlock {
    fn accepts_cursor(&self, cursor: Cursor, quantum: u32) -> bool {
        if cursor.entered { return true; }
        if quantum == 0 && self.entry_needs_credit { return false; }
        self.view_phi_preds.as_ref().is_none_or(|preds| {
            cursor.predecessor.is_some_and(|p| preds.contains(&p) || self.moves.iter().any(|(pred, _)| *pred == p))
        })
    }
}
pub(crate) struct Kernel {
    field_checks: Vec<Box<[(usize, Payload)]>>,
    updates: HashMap<(usize, usize), Update>,
    #[allow(dead_code)]
    send_sites: HashMap<(usize, usize), Box<DirectSendSite>>,
    blocks: Vec<Option<LoopBlock>>,
    registers: Arc<[Register]>,
    views: Arc<[ViewSpec]>,
    masks: Arc<[u64]>,
    row_targets: u64,
    entry: Entry,
}
enum InlineLeaf {
    Scalar(Arc<Function>),
    Aggregate(Arc<Function>),
}
pub(super) struct Plan {
    live_reads: Vec<bool>,
    field_checks: Vec<Box<[(usize, Payload)]>>,
    updates: HashMap<(usize, usize), Update>,
    leaves: HashMap<String, InlineLeaf>,
    send_sites: HashMap<(usize, usize), Box<DirectSendSite>>,
    blocks: Vec<Option<LoopBlock>>,
    registers: Vec<Register>,
    indices: Vec<Option<usize>>,
    slots: Vec<Slot>,
    views: Vec<ViewSpec>,
}
// Published code and block descriptors are immutable. Every invocation has
// exclusive access to a private Window and its Actor's register file.
unsafe impl Send for Kernel {}
unsafe impl Sync for Kernel {}

/// Owned async machine with a reusable proof of its scalar register variants.
/// Container proofs travel with the register frame saved and restored on calls.
pub(crate) struct FrameMachine {
    machine: Machine,
    validated: Option<Validated>,
}
pub(crate) struct Validated {
    layout: Arc<[Register]>,
    present: ValidSlots,
    literals_ok: bool,
}
pub(crate) struct ViewCache {
    layout: Arc<[ViewSpec]>,
    masks: Arc<[u64]>,
    views_checked: u64,
    views_present: u64,
    // A Phi can carry the allocation through a register with no read view.
    // Cache only the checked element variant. Buffer addresses are always reloaded.
    sequence_proofs: Vec<Option<Payload>>,
}
impl ViewCache {
    pub(crate) fn proof(&self, reg: Reg) -> Option<Payload> {
        self.sequence_proofs.get(reg.0).copied().flatten()
    }
    pub(crate) fn restore_proof(&mut self, reg: Reg, proof: Option<Payload>) {
        if let Some(slot) = self.sequence_proofs.get_mut(reg.0) { *slot = proof; }
    }
    pub(crate) fn invalidate(&mut self, reg: Reg) {
        self.restore_proof(reg, None);
        let keep = !self.masks[reg.0];
        self.views_checked &= keep;
        self.views_present &= keep;
    }
    #[inline]
    pub(crate) fn clear(&mut self) {
        self.views_checked = 0;
        self.views_present = 0;
        self.sequence_proofs.clear();
    }
}
enum ValidSlots {
    Inline([u64; 1]),
    Wide(Box<[u64]>),
}
impl ValidSlots {
    fn as_slice(&self) -> &[u64] {
        match self { Self::Inline(bits) => bits, Self::Wide(bits) => bits }
    }
    fn check_detailed(regs: &[Register], values: &[Option<Value>]) -> Option<(Self, bool, bool)> {
        let groups = regs.len().div_ceil(64).max(1);
        let mut slots = if groups == 1 {
            Self::Inline([0])
        } else {
            Self::Wide(vec![0; groups].into_boxed_slice())
        };
        let bits: &mut [u64] = match &mut slots {
            Self::Inline(bits) => bits,
            Self::Wide(bits) => bits,
        };
        let mut stable = true;
        let mut literals_ok = true;
        for (i, reg) in regs.iter().enumerate() {
            let value = match values.get(reg.id.0)? {
                Some(v) => reg.kind.matches_value(v)?,
                None => { stable = false; continue; }
            };
            bits[i / 64] |= 1 << (i % 64);
            let lit_ok = reg.literal.is_none_or(|bits| bits == value);
            stable &= lit_ok;
            literals_ok &= lit_ok;
        }
        Some((slots, stable, literals_ok))
    }
    #[cfg(test)]
    fn check(regs: &[Register], values: &[Option<Value>]) -> Option<(Self, bool)> {
        Self::check_detailed(regs, values).map(|(slots, stable, _)| (slots, stable))
    }
}

impl ViewSpec {
    fn for_op(f: &Function, op: &Op) -> Option<Self> {
        let (reg, kind) = match *op {
            Op::Len { source, .. } => (source, ViewKind::LenOnly),
            Op::Capacity { source, .. } => (source, ViewKind::Capacity),
            Op::Test { source, .. } | Op::Extract { source, .. } if aggregate::sum_view(&f.kinds[source.0]).is_some() =>
                (source, aggregate::sum_view(&f.kinds[source.0]).unwrap()),
            Op::Test { source, variant, .. } => (source, ViewKind::Test(variant)),
            Op::Extract { source, variant, dest } => (source, ViewKind::Extract(variant, Payload::from_shape(&f.kinds[dest.0])?)),
            Op::Index { source, dest, .. } => (source, match f.kinds[source.0] {
                ValueShape::Binary => ViewKind::Binary,
                _ if record::width(f, op).is_some() => ViewKind::RecordSeq,
                _ => ViewKind::ScalarSeq(Payload::from_shape(&f.kinds[dest.0])?),
            }),
            Op::Field { source, .. } => (source, ViewKind::RecordFields),
            _ => return None,
        };
        Some(Self { reg, kind })
    }
}

fn validate_views_mask(cache: &mut ViewCache, fields: &[Box<[(usize, Payload)]>], values: &[Option<Value>], mut need: u64) -> Option<u64> {
    let mut present = 0u64;
    while need != 0 {
        let i = need.trailing_zeros() as usize;
        need &= need - 1;
        let spec = cache.layout[i];
        let Some(value) = values.get(spec.reg.0)? else { continue };
        let ok = match (&spec.kind, value) {
            (
                ViewKind::LenOnly,
                Value::Bytes(_)
                | Value::Array(_)
                | Value::Slice(_)
                | Value::Vector { .. }
                | Value::Text(_)
                | Value::Map(_),
            ) => true,
            (ViewKind::Binary, Value::Bytes(_)) => true,
            (ViewKind::ScalarSeq(elem), Value::Vector { elements: v, .. }) => {
                if cache.proof(spec.reg) == Some(*elem) {
                    true
                } else {
                    #[cfg(test)]
                    {
                        test_counters::SEQ_SCANS.set(test_counters::SEQ_SCANS.get() + 1);
                        test_counters::SEQ_ELEM_CHECKS.set(test_counters::SEQ_ELEM_CHECKS.get() + v.len() as u64);
                    }
                    let valid = v.iter().all(|item| elem.matches_value(item).is_some());
                    if valid {
                        if cache.sequence_proofs.is_empty() { cache.sequence_proofs.resize(values.len(), None); }
                        cache.restore_proof(spec.reg, Some(*elem));
                    }
                    valid
                }
            }
            (ViewKind::ScalarSeq(elem), Value::Array(v) | Value::Slice(v)) => {
                if cache.proof(spec.reg) == Some(*elem) {
                    true
                } else {
                    #[cfg(test)]
                    {
                        test_counters::SEQ_SCANS.set(test_counters::SEQ_SCANS.get() + 1);
                        test_counters::SEQ_ELEM_CHECKS.set(test_counters::SEQ_ELEM_CHECKS.get() + v.len() as u64);
                    }
                    let valid = v.iter().all(|item| elem.matches_value(item).is_some());
                    if valid {
                        if cache.sequence_proofs.is_empty() { cache.sequence_proofs.resize(values.len(), None); }
                        cache.restore_proof(spec.reg, Some(*elem));
                    }
                    valid
                }
            }
            (ViewKind::RecordFields | ViewKind::FlatRecord { .. } | ViewKind::RecordTarget(_), Value::Record(vals)) => {
                let layout_ok = match spec.kind {
                    ViewKind::FlatRecord { width, capacity } => vals.len() == width && vals.capacity() == capacity,
                    ViewKind::RecordTarget(n) => vals.len() == n && vals.capacity() == n,
                    _ => true,
                };
                layout_ok && fields[i].iter().all(|&(index, kind)| vals.get(index).and_then(|v| kind.matches_value(v)).is_some())
            }
            (ViewKind::RecordSeq, Value::Vector { .. }) => true,
            (ViewKind::WordOption(_), Value::None) => true,
            (ViewKind::WordOption(false), Value::Some(inner)) => matches!(**inner, Value::U64(_)),
            (ViewKind::WordOption(true), Value::Some(inner)) => matches!(**inner, Value::Bool(_)),
            (ViewKind::WordResult, Value::Ok(v) | Value::Err(v)) => matches!(**v, Value::U64(_)),
            (ViewKind::Capacity, Value::Vector { .. }) => true,
            (ViewKind::Test(_), v) => Machine::sum_parts(v).is_some(),
            (ViewKind::Extract(expected, kind), v) => Machine::sum_parts(v).is_some_and(|(actual, payload)| actual == *expected && payload.and_then(|v| kind.matches_value(v)).is_some()),
            _ => false,
        };
        if ok { present |= 1u64 << i; }
    }
    Some(present)
}

fn read_view(spec: &ViewSpec, values: &mut [Option<Value>]) -> ReadView {
    if matches!(spec.kind, ViewKind::FlatRecord { .. }) {
        let Some(Value::Record(fields)) = &mut values[spec.reg.0] else { unreachable!() };
        return ReadView::buffer(fields.as_mut_ptr().cast(), fields.len() as u64);
    }
    let Some(value) = values.get(spec.reg.0).and_then(Option::as_ref) else {
        return ReadView::EMPTY;
    };
    if let ViewKind::WordOption(is_bool) = spec.kind {
        let (tag, bits) = match value {
            Value::None => (0, 0),
            Value::Some(inner) => match (is_bool, &**inner) {
                (false, Value::U64(bits)) => (1, *bits),
                (true, Value::Bool(flag)) => (1, u64::from(*flag)),
                _ => unreachable!(),
            },
            _ => unreachable!(),
        };
        return ReadView { sum: WordSum { tag, bits } };
    }
    if spec.kind == ViewKind::WordResult {
        let (Value::Ok(inner) | Value::Err(inner)) = value else { unreachable!() };
        let Value::U64(bits) = **inner else { unreachable!() };
        return ReadView { sum: WordSum { bits, tag: u64::from(matches!(value, Value::Err(_))) } };
    }
    let word = match (spec.kind, value) {
        (ViewKind::Capacity, Value::Vector { capacity, .. }) => Some(*capacity as u64),
        (ViewKind::Test(expected), v) => Machine::sum_parts(v).map(|(actual, _)| u64::from(actual == expected)),
        (ViewKind::Extract(_, kind), v) => Machine::sum_parts(v).and_then(|(_, inner)| kind.matches_value(inner?)),
        _ => None,
    };
    if let Some(len) = word { return ReadView::buffer(std::ptr::null(), len); }
    match value {
        Value::Bytes(bytes) => ReadView::buffer(bytes.as_ptr(), bytes.len() as u64),
        Value::Array(v) | Value::Slice(v) => {
            ReadView::buffer(v.as_ptr().cast(), v.len() as u64)
        }
        Value::Vector { elements: v, .. } => {
            ReadView::buffer(v.as_ptr().cast(), v.len() as u64)
        }
        Value::Record(vals) => ReadView::buffer(vals.as_ptr().cast(), vals.len() as u64),
        Value::Text(s) => ReadView::buffer(std::ptr::null(), s.len() as u64),
        Value::Map(m) => ReadView::buffer(std::ptr::null(), m.len() as u64),
        _ => ReadView::EMPTY,
    }
}
impl From<Machine> for FrameMachine {
    fn from(machine: Machine) -> Self { Self { machine, validated: None } }
}
impl std::ops::Deref for FrameMachine {
    type Target = Machine;
    fn deref(&self) -> &Machine { &self.machine }
}
impl std::ops::DerefMut for FrameMachine {
    fn deref_mut(&mut self) -> &mut Machine {
        if let Some(memory) = &mut self.machine.memory { memory.views = None; }
        self.for_jit()
    }
}
impl FrameMachine {
    /// Generic JIT primitives write through Machine::store and take_return.
    pub(crate) fn for_jit(&mut self) -> &mut Machine {
        self.validated = None;
        &mut self.machine
    }
    // Code pin transfers only touch the code cache. They leave register values
    // and their initialization state intact across scheduler handoffs.
    pub(crate) fn take_jit_body(&mut self) -> Result<(Arc<Function>, Arc<super::Body>), Fault> {
        self.machine.take_jit_body()
    }
    pub(crate) fn keep_jit_body(&mut self, pin: (Arc<Function>, Arc<super::Body>)) {
        self.machine.active_body = Some(pin);
    }
}
fn is_view_container(shape: &ValueShape) -> bool {
    matches!(
        shape,
        ValueShape::Binary
            | ValueShape::Array(_, _)
            | ValueShape::Slice(_)
            | ValueShape::Vector(_)
            | ValueShape::Option(_) | ValueShape::Result(_, _) | ValueShape::Enum { .. }
            | ValueShape::Struct { .. }
            | ValueShape::Text
            | ValueShape::HeapText
            | ValueShape::Map(_)
    )
}

pub(super) fn is_scalar_phi(f: &Function, op: &Op) -> bool {
    matches!(op, Op::Phi { dest, .. } if Payload::from_shape(&f.kinds[dest.0]).is_some())
}

fn supported_op(f: &Function, op: &Op) -> bool {
    match op {
        Op::Const { dest, value } => {
            Payload::from_shape(&f.kinds[dest.0]).is_some() && literal_bits(value).is_some()
        }
        Op::Phi { dest, sources } => {
            Payload::from_shape(&f.kinds[dest.0]).is_some()
                || (is_view_container(&f.kinds[dest.0])
                    && sources.iter().any(|(_, src)| src == dest))
        }
        Op::Clone { dest, source } => {
            Payload::from_shape(&f.kinds[dest.0]).is_some() && f.kinds[dest.0] == f.kinds[source.0]
        }
        Op::Equal { left, .. } => Payload::from_shape(&f.kinds[left.0]).is_some(),
        Op::Unary { dest, op, value } => match (op, &f.kinds[value.0]) {
            (Unary::Not, ValueShape::Bool) => true,
            (Unary::IntCast, ValueShape::I64 | ValueShape::U64 | ValueShape::Narrow(_)) => {
                matches!(f.kinds[dest.0], ValueShape::I64 | ValueShape::U64 | ValueShape::Narrow(_))
            }
            (Unary::ToU64Bits, ValueShape::I64 | ValueShape::U64 | ValueShape::Narrow(_)) => {
                f.kinds[dest.0] == ValueShape::U64
            }
            (Unary::BitNot, ValueShape::I64 | ValueShape::U64 | ValueShape::Narrow(_)) => true,
            (Unary::Neg, ValueShape::I64 | ValueShape::Float(_)) => true,
            (Unary::Neg, ValueShape::Narrow(k)) if k.signed() => true,
            _ => false,
        },
        Op::Binary { op, left, .. } => match &f.kinds[left.0] {
            ValueShape::I64 | ValueShape::U64 | ValueShape::Narrow(_) => true,
            ValueShape::Float(FloatKind::F32 | FloatKind::F64) => !matches!(op, Binary::Bits(_)),
            ValueShape::Bool => *op == Binary::NotEqual,
            ValueShape::Char => matches!(
                op,
                Binary::Less
                    | Binary::LessEqual
                    | Binary::Greater
                    | Binary::GreaterEqual
                    | Binary::NotEqual
            ),
            _ => false,
        },
        Op::Test { .. } | Op::Capacity { .. } => true,
        Op::Extract { dest, .. } => Payload::from_shape(&f.kinds[dest.0]).is_some(),
        Op::Len { dest, source } => {
            f.kinds[dest.0] == ValueShape::U64
                && matches!(
                    f.kinds[source.0],
                    ValueShape::Binary
                        | ValueShape::Array(_, _)
                        | ValueShape::Slice(_)
                        | ValueShape::Vector(_)
                        | ValueShape::Text
                        | ValueShape::HeapText
                        | ValueShape::Map(_)
                )
        }
        Op::Index { dest, source, index } => {
            if !matches!(f.kinds[index.0], ValueShape::I64 | ValueShape::U64) {
                return false;
            }
            match &f.kinds[source.0] {
                ValueShape::Binary => {
                    matches!(f.kinds[dest.0], ValueShape::U64 | ValueShape::Narrow(NarrowInt::U8))
                }
                ValueShape::Array(elem, _) | ValueShape::Slice(elem) | ValueShape::Vector(elem) => {
                    Payload::from_shape(elem).is_some()
                        && Payload::from_shape(&f.kinds[dest.0]) == Payload::from_shape(elem)
                }
                _ => false,
            }
        }
        Op::Field { dest, source, .. } => {
            matches!(f.kinds[source.0], ValueShape::Struct { .. })
                && Payload::from_shape(&f.kinds[dest.0]).is_some()
        }
        _ => false,
    }
}

/// Scalar registers touched by a supported op (excluding read-only view sources
/// and invariant self-referencing view Phis).
fn scalar_regs_of<'a>(f: &'a Function, op: &'a Op) -> impl Iterator<Item = Reg> + 'a {
    let skip_all = direct_send(op) || matches!(op, Op::Phi { dest, .. } if Payload::from_shape(&f.kinds[dest.0]).is_none());
    let view_source = match op {
        Op::Test { source, .. } | Op::Extract { source, .. } | Op::Capacity { source, .. } |
        Op::Len { source, .. } | Op::Index { source, .. } | Op::Field { source, .. } => Some(*source),
        _ => None,
    };
    let aggregate = record::width(f, op).is_some() || matches!(op, Op::Record { .. } | Op::Call { .. } | Op::MapGet { .. } | Op::MapPut { .. } | Op::MapRemove { .. } | Op::VecInsert { .. } | Op::VecPush { .. } | Op::BinaryPush { .. } | Op::WithIndex { .. });
    defined_register_iter(op)
        .chain(operand_iter(op))
        .filter(move |&r| !skip_all && view_source != Some(r) && (!aggregate || Payload::from_shape(&f.kinds[r.0]).is_some()))
}

fn direct_send(op: &Op) -> bool {
    matches!(op, Op::CallUnit { name, .. } if celc_async_mir::owned::is_direct_send(name))
}

fn scalar_send<'a>(f: &Function, op: &'a Op, row_widths: &[Option<usize>]) -> Option<(&'a str, &'a [Reg])> {
    let Op::CallUnit { name, args } = op else { return None };
    let (receiver, payload) = args.split_first()?;
    // A projected record aliases its source until the window writes it back.
    // Run its send at the managed checkpoint after that writeback.
    if !direct_send(op)
        || row_widths[receiver.0].is_some()
        || !matches!(f.kinds[receiver.0], ValueShape::Struct { .. })
    {
        return None;
    }
    let ok = payload.iter().all(|reg| row_widths[reg.0].is_none());
    ok.then_some((name, args))
}

/// Cold compile-time diagnostic helper: explains why `scalar::Plan::prepare`
/// skipped a function or individual blocks.
#[cfg(test)]
pub(crate) fn explain_scalar_skip(f: &Function) -> Vec<String> {
    explain_skip(f, |_, _, op| supported_op(f, op) || record::width(f, op).is_some())
}
fn explain_skip(f: &Function, admitted: impl Fn(usize, usize, &Op) -> bool) -> Vec<String> {
    let total_ops: usize = f.blocks.iter().map(|b| b.operations.len()).sum();
    if f.blocks.len() > 128 || total_ops > 1024 {
        return vec![format!(
            "size limit exceeded (blocks={}, ops={total_ops})",
            f.blocks.len()
        )];
    }
    let mut reasons = Vec::new();
    let mut has_any_backedge = false;
    for (index, block) in f.blocks.iter().enumerate() {
        let (condition, backedge) = match block.exit.as_ref() {
            Some(Exit::Jump(t)) => (None, t.0 <= index),
            Some(Exit::Branch { condition, yes, no }) => {
                (Some(*condition), yes.0 <= index || no.0 <= index)
            }
            other => {
                reasons.push(format!("block {index}: non-loop exit {other:?}"));
                continue;
            }
        };
        has_any_backedge |= backedge;
        if let Some((op_idx, op)) = block
            .operations
            .iter()
            .enumerate()
            .find(|(pc, op)| !admitted(index, *pc, op))
        {
            let label = match op {
                Op::Call { name, .. } | Op::CallUnit { name, .. } => format!("Call({name})"),
                _ => format!("{op:?}"),
            };
            reasons.push(format!("block {index} op {op_idx}: unsupported op {label}"));
            continue;
        }
        let used = block
            .operations
            .iter()
            .flat_map(|op| scalar_regs_of(f, op))
            .chain(condition);
        if let Some(reg) = used
            .into_iter()
            .find(|reg| Payload::from_shape(&f.kinds[reg.0]).is_none())
        {
            reasons.push(format!(
                "block {index}: non-scalar register r{} ({:?})",
                reg.0, f.kinds[reg.0]
            ));
        }
    }
    if !has_any_backedge {
        reasons.push("no loop backedge".into());
    }
    reasons
}
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Payload {
    Signed,
    Unsigned,
    Bool,
    Narrow(NarrowInt),
    Char,
    F32,
    F64,
}

#[derive(Clone, Copy)]
struct Slot { offset: i32, kind: Payload, literal: Option<u64> }

struct Register { id: Reg, kind: Payload, literal: Option<u64> }

#[cfg(test)]
#[test]
fn loop_entry_checks_initialized_literal_values_as_well_as_types() {
    let registers = [
        Register { id: Reg(0), kind: Payload::Signed, literal: Some((-7_i64) as u64) },
        Register { id: Reg(1), kind: Payload::Bool, literal: None },
    ];
    let check = |values: &[Option<Value>]| {
        ValidSlots::check(&registers, values).map(|(present, stable)| (present.as_slice()[0], stable))
    };
    assert_eq!(check(&[Some(Value::I64(-7)), Some(Value::Bool(false))]), Some((3, true)));
    assert_eq!(check(&[Some(Value::I64(7)), Some(Value::Bool(false))]), Some((3, false)));
    assert_eq!(check(&[Some(Value::I64(-7)), None]), Some((1, false)));
    assert_eq!(check(&[Some(Value::U64(7)), Some(Value::Bool(true))]), None);
}

fn literal_bits(value: &Value) -> Option<u64> {
    match value {
        Value::I64(v) => Some(*v as u64),
        Value::U64(v) => Some(*v),
        Value::Bool(v) => Some(u64::from(*v)),
        Value::Char(v) => Some(u64::from(*v as u32)),
        Value::Float(FloatValue::F32(bits)) => Some(u64::from(*bits)),
        Value::Float(FloatValue::F64(bits)) => Some(*bits),
        _ => None,
    }
}

impl Payload {
    fn from_shape(shape: &ValueShape) -> Option<Self> {
        match shape {
            ValueShape::I64 => Some(Self::Signed),
            ValueShape::U64 => Some(Self::Unsigned),
            ValueShape::Bool => Some(Self::Bool),
            ValueShape::Narrow(kind) => Some(Self::Narrow(*kind)),
            ValueShape::Char => Some(Self::Char),
            ValueShape::Float(FloatKind::F32) => Some(Self::F32),
            ValueShape::Float(FloatKind::F64) => Some(Self::F64),
            _ => None,
        }
    }
    fn matches_value(self, value: &Value) -> Option<u64> {
        match (value, self) {
            (Value::I64(v), Self::Signed) => Some(*v as u64),
            (Value::U64(v), Self::Unsigned) => Some(*v),
            (Value::Bool(v), Self::Bool) => Some(u64::from(*v)),
            (Value::I64(v), Self::Narrow(k)) if k.signed() && k.contains(i128::from(*v)) => Some(*v as u64),
            (Value::U64(v), Self::Narrow(k)) if !k.signed() && k.contains(i128::from(*v)) => Some(*v),
            (Value::Char(v), Self::Char) => Some(u64::from(*v as u32)),
            (Value::Float(FloatValue::F32(bits)), Self::F32) => Some(u64::from(*bits)),
            (Value::Float(FloatValue::F64(bits)), Self::F64) => Some(*bits),
            _ => None,
        }
    }
    fn sample_value(self) -> Value {
        match self {
            Self::Signed => Value::I64(0),
            Self::Unsigned => Value::U64(0),
            Self::Bool => Value::Bool(false),
            Self::Narrow(k) if k.signed() => Value::I64(0),
            Self::Narrow(_) => Value::U64(0),
            Self::Char => Value::Char('\0'),
            Self::F32 => Value::Float(FloatValue::F32(0)),
            Self::F64 => Value::Float(FloatValue::F64(0)),
        }
    }
    fn payload_addr(sample: &Value) -> usize {
        match sample {
            Value::I64(x) => std::ptr::from_ref(x).addr(),
            Value::U64(x) => std::ptr::from_ref(x).addr(),
            Value::Bool(x) => std::ptr::from_ref(x).addr(),
            Value::Char(x) => std::ptr::from_ref(x).addr(),
            Value::Float(FloatValue::F32(x)) => std::ptr::from_ref(x).addr(),
            Value::Float(FloatValue::F64(x)) => std::ptr::from_ref(x).addr(),
            _ => unreachable!(),
        }
    }
    // Each kernel belongs to this process and this Rust build. Derive the
    // payload offset from a live variant instead of assuming an enum layout.
    fn slot(self, reg: Reg, literal: Option<u64>) -> Option<Slot> {
        let sample = Some(self.sample_value());
        let field = Self::payload_addr(sample.as_ref().unwrap());
        let offset = reg.0.checked_mul(std::mem::size_of_val(&sample))?
            .checked_add(field - std::ptr::from_ref(&sample).addr())?;
        Some(Slot { offset: offset.try_into().ok()?, kind: self, literal })
    }
    fn value_offset(self) -> usize {
        let sample = self.sample_value();
        Self::payload_addr(&sample) - std::ptr::from_ref(&sample).addr()
    }
    fn load(self, b: &mut FunctionBuilder, base: V, offset: i32) -> V {
        match self {
            Self::Bool => {
                let byte = b.ins().load(types::I8, MemFlags::trusted(), base, offset);
                b.ins().uextend(types::I64, byte)
            }
            Self::F32 | Self::Char => {
                let bits = b.ins().load(types::I32, MemFlags::trusted(), base, offset);
                b.ins().uextend(types::I64, bits)
            }
            Self::Signed | Self::Unsigned | Self::Narrow(_) | Self::F64 => {
                b.ins().load(types::I64, MemFlags::trusted(), base, offset)
            }
        }
    }
}
fn word(b: &mut FunctionBuilder, base: V, slot: Slot) -> V {
    slot.kind.load(b, base, slot.offset)
}
fn store(b: &mut FunctionBuilder, base: V, slot: Slot, value: V) {
    let value = match slot.kind {
        Payload::Bool => b.ins().icmp_imm(IntCC::NotEqual, value, 0),
        Payload::F32 | Payload::Char => b.ins().ireduce(types::I32, value),
        _ => value,
    };
    b.ins().store(MemFlags::trusted(), value, base, slot.offset);
}
fn at(b: &mut FunctionBuilder, state: V, ty: Type, offset: usize) -> V {
    b.ins().load(ty, MemFlags::trusted(), state, offset as i32)
}
fn set(b: &mut FunctionBuilder, state: V, value: V, offset: usize) {
    b.ins()
        .store(MemFlags::trusted(), value, state, offset as i32);
}
struct Meter {
    state: V,
    policy: V,
    sig: cranelift_codegen::ir::SigRef,
    cancel: V,
    shared_failed: V,
    fuel: Variable,
    quantum: Variable,
    touched: Variable,
    done: Block,
}
impl Meter {
    fn position(&self, b: &mut FunctionBuilder, op: Option<usize>) {
        let entered = b.ins().iconst(types::I32, i64::from(op.is_some()));
        let operation = b.ins().iconst(types::I32, op.unwrap_or(0) as i64);
        set(
            b,
            self.state,
            entered,
            std::mem::offset_of!(Window, entered),
        );
        set(
            b,
            self.state,
            operation,
            std::mem::offset_of!(Window, next_op),
        );
    }
    fn check_policy(&self, b: &mut FunctionBuilder, check: V, op: Option<usize>, work: u64) {
        let external = b.create_block();
        let allowed = b.create_block();
        let host = b.create_block();
        let denied = b.create_block();
        b.ins().brif(check, external, &[], allowed, &[]);
        b.switch_to_block(external);
        let native = b.ins().icmp_imm(IntCC::NotEqual, self.shared_failed, 0);
        let test_flags = b.create_block();
        b.ins().brif(native, test_flags, &[], host, &[]);
        b.switch_to_block(test_flags);
        let cancelled = b.ins().atomic_load(types::I8, MemFlags::trusted(), self.cancel);
        let failed = b.ins().atomic_load(types::I8, MemFlags::trusted(), self.shared_failed);
        let interrupted = b.ins().bor(cancelled, failed);
        b.ins().brif(interrupted, host, &[], allowed, &[]);
        b.switch_to_block(host);
        let fuel = b.use_var(self.fuel);
        let work = b.ins().iconst(types::I64, work as i64);
        let call = b.ins().call_indirect(self.sig, self.policy, &[self.state, fuel, work]);
        let failed = b.inst_results(call)[0];
        b.ins().brif(failed, denied, &[], allowed, &[]);
        b.switch_to_block(denied);
        self.position(b, op);
        let code = b.ins().iconst(types::I32, i64::from(CONTROL));
        b.ins().jump(self.done, &[code]);
        b.switch_to_block(allowed);
    }
    fn charge(&self, b: &mut FunctionBuilder, op: Option<usize>, work: u64, inputs: i64, check: Option<V>) {
        // 1/2 denote fixed scalar inputs. A block entry or terminator (3)
        // accounts for the entire live set, which bounds all scalar inputs.
        let kind = b.ins().iconst(types::I32, inputs);
        let peak = if inputs == 3 {
            kind
        } else {
            let seen = b.use_var(self.touched);
            b.ins().umax(seen, kind)
        };
        b.def_var(self.touched, peak);
        if work == 0 {
            if let Some(check) = check {
                self.check_policy(b, check, op, 0);
            }
            return;
        }
        let fuel = b.use_var(self.fuel);
        let quantum = b.use_var(self.quantum);
        let take = b.create_block();
        let exhausted = b.create_block();
        b.ins().brif(quantum, take, &[], exhausted, &[]);
        b.switch_to_block(exhausted);
        self.position(b, op);
        let result = b.ins().iconst(types::I32, i64::from(READY));
        b.ins().jump(self.done, &[result]);
        b.switch_to_block(take);
        let work_val = b.ins().iconst(types::I64, work as i64);
        if let Some(check) = check {
            self.check_policy(b, check, op, work);
        }
        let fuel = b.ins().isub(fuel, work_val);
        let enough = b.ins().icmp_imm(IntCC::UnsignedGreaterThanOrEqual, quantum, work as i64);
        let diff = b.ins().iadd_imm(quantum, -(work as i64));
        let zero = b.ins().iconst(types::I32, 0);
        let quantum = b.ins().select(enough, diff, zero);
        b.def_var(self.fuel, fuel);
        b.def_var(self.quantum, quantum);
    }
}
fn binary_can_fault(op: Binary, shape: &ValueShape, rhs_const: Option<u64>) -> bool {
    match shape {
        ValueShape::Float(_) | ValueShape::Bool | ValueShape::Char => false,
        ValueShape::Narrow(_) => matches!(
            op,
            Binary::Add
                | Binary::Subtract
                | Binary::Multiply
                | Binary::Divide
                | Binary::Remainder
                | Binary::Bits(Bitwise::Left | Bitwise::Right)
        ),
        ValueShape::I64 | ValueShape::U64 => {
            let signed = matches!(shape, ValueShape::I64);
            match op {
                Binary::Add | Binary::Subtract | Binary::Multiply => true,
                Binary::Divide | Binary::Remainder => {
                    if !signed {
                        rhs_const.is_none_or(|d| d == 0)
                    } else {
                        !rhs_const.is_some_and(|bits| {
                            let d = bits as i64;
                            d != 0 && d != -1
                        })
                    }
                }
                Binary::Bits(Bitwise::Left | Bitwise::Right) => rhs_const.is_none_or(|s| s >= 64),
                _ => false,
            }
        }
        _ => true,
    }
}

fn unpack_float(b: &mut FunctionBuilder, raw: V, kind: FloatKind) -> V {
    match kind {
        FloatKind::F32 => {
            let bits = b.ins().ireduce(types::I32, raw);
            b.ins().bitcast(types::F32, MemFlags::new(), bits)
        }
        FloatKind::F64 => b.ins().bitcast(types::F64, MemFlags::new(), raw),
    }
}

fn pack_float(b: &mut FunctionBuilder, val: V, kind: FloatKind) -> V {
    match kind {
        FloatKind::F32 => {
            let bits = b.ins().bitcast(types::I32, MemFlags::new(), val);
            b.ins().uextend(types::I64, bits)
        }
        FloatKind::F64 => b.ins().bitcast(types::I64, MemFlags::new(), val),
    }
}

fn emit_word_op(
    b: &mut FunctionBuilder,
    f: &Function,
    op: &Op,
    dummy_fault: Block,
    ctx: &EmitCtx<'_>,
    read: impl Fn(&mut FunctionBuilder, Reg) -> V,
    const_rhs: impl Fn(Reg) -> Option<u64>,
) -> Result<(Reg, V, Option<OpFault>), String> {
    let view_index = || { let spec = ViewSpec::for_op(f, op).expect("view operation"); ctx.specs.iter().position(|v| *v == spec).expect("planned view") };
    let mut fault = None;
    let mut arith_target = |b: &mut FunctionBuilder| {
        let block = b.create_block();
        b.append_block_param(block, types::I8);
        fault = Some(OpFault::Arithmetic(block));
        block
    };
    let (dest, val) = match op {
        Op::Const { dest, value } => {
            (*dest, b.ins().iconst(types::I64, literal_bits(value).unwrap() as i64))
        }
        Op::Clone { dest, source } => (*dest, read(b, *source)),
        Op::Equal { dest, left, right } => {
            let x = read(b, *left);
            let y = read(b, *right);
            let eq = match f.kinds[left.0] {
                ValueShape::Float(kind) => {
                    let fx = unpack_float(b, x, kind);
                    let fy = unpack_float(b, y, kind);
                    b.ins().fcmp(FloatCC::Equal, fx, fy)
                }
                _ => b.ins().icmp(IntCC::Equal, x, y),
            };
            (*dest, b.ins().uextend(types::I64, eq))
        }
        Op::Unary { dest, op, value } => {
            let x = read(b, *value);
            let v = match (op, &f.kinds[value.0]) {
                (Unary::Not, _) => b.ins().bxor_imm(x, 1),
                (Unary::IntCast | Unary::ToU64Bits, _) => x,
                (Unary::BitNot, ValueShape::Narrow(kind)) if !kind.signed() => {
                    let inv = b.ins().bnot(x);
                    let mask = (1i64 << kind.bits()) - 1;
                    b.ins().band_imm(inv, mask)
                }
                (Unary::BitNot, _) => b.ins().bnot(x),
                (Unary::Neg, ValueShape::Float(kind)) => {
                    let fx = unpack_float(b, x, *kind);
                    let neg = b.ins().fneg(fx);
                    pack_float(b, neg, *kind)
                }
                (Unary::Neg, ValueShape::Narrow(kind)) => {
                    let min_val = -(1i64 << (kind.bits() - 1));
                    let min = b.ins().icmp_imm(IntCC::Equal, x, min_val);
                    let ok = b.create_block();
                    let err = arith_target(b);
                    let code = b.ins().iconst(types::I8, 0);
                    b.ins().brif(min, err, &[code], ok, &[]);
                    b.switch_to_block(ok);
                    b.ins().ineg(x)
                }
                (Unary::Neg, _) => {
                    let min = b.ins().icmp_imm(IntCC::Equal, x, i64::MIN);
                    let ok = b.create_block();
                    let err = arith_target(b);
                    let code = b.ins().iconst(types::I8, 0);
                    b.ins().brif(min, err, &[code], ok, &[]);
                    b.switch_to_block(ok);
                    b.ins().ineg(x)
                }
            };
            (*dest, v)
        }
        Op::Binary {
            dest,
            op,
            left,
            right,
        } => {
            let x = read(b, *left);
            let y = read(b, *right);
            let shape = &f.kinds[left.0];
            let v = match shape {
                ValueShape::Float(kind) => {
                    let fx = unpack_float(b, x, *kind);
                    let fy = unpack_float(b, y, *kind);
                    match op {
                        Binary::Add => {
                            let r = b.ins().fadd(fx, fy);
                            pack_float(b, r, *kind)
                        }
                        Binary::Subtract => {
                            let r = b.ins().fsub(fx, fy);
                            pack_float(b, r, *kind)
                        }
                        Binary::Multiply => {
                            let r = b.ins().fmul(fx, fy);
                            pack_float(b, r, *kind)
                        }
                        Binary::Divide => {
                            let r = b.ins().fdiv(fx, fy);
                            pack_float(b, r, *kind)
                        }
                        Binary::Remainder => {
                            let (sig, func_ptr) = match kind {
                                FloatKind::F32 => (
                                    ctx.frem_f32_sig,
                                    scalar_frem_f32 as *const () as usize as i64,
                                ),
                                FloatKind::F64 => (
                                    ctx.frem_f64_sig,
                                    scalar_frem_f64 as *const () as usize as i64,
                                ),
                            };
                            let callee = b.ins().iconst(ctx.ptr, func_ptr);
                            let call = b.ins().call_indirect(sig, callee, &[fx, fy]);
                            let r = b.inst_results(call)[0];
                            pack_float(b, r, *kind)
                        }
                        Binary::Less => {
                            let c = b.ins().fcmp(FloatCC::LessThan, fx, fy);
                            b.ins().uextend(types::I64, c)
                        }
                        Binary::LessEqual => {
                            let c = b.ins().fcmp(FloatCC::LessThanOrEqual, fx, fy);
                            b.ins().uextend(types::I64, c)
                        }
                        Binary::Greater => {
                            let c = b.ins().fcmp(FloatCC::GreaterThan, fx, fy);
                            b.ins().uextend(types::I64, c)
                        }
                        Binary::GreaterEqual => {
                            let c = b.ins().fcmp(FloatCC::GreaterThanOrEqual, fx, fy);
                            b.ins().uextend(types::I64, c)
                        }
                        Binary::NotEqual => {
                            let c = b.ins().fcmp(FloatCC::NotEqual, fx, fy);
                            b.ins().uextend(types::I64, c)
                        }
                        Binary::Bits(_) => return Err("bitwise op on float".into()),
                    }
                }
                ValueShape::Bool => {
                    let ne = b.ins().icmp(IntCC::NotEqual, x, y);
                    b.ins().uextend(types::I64, ne)
                }
                ValueShape::Char => {
                    let cc = match op {
                        Binary::Less => IntCC::UnsignedLessThan,
                        Binary::LessEqual => IntCC::UnsignedLessThanOrEqual,
                        Binary::Greater => IntCC::UnsignedGreaterThan,
                        Binary::GreaterEqual => IntCC::UnsignedGreaterThanOrEqual,
                        Binary::NotEqual => IntCC::NotEqual,
                        _ => return Err(format!("unsupported char binary op {op:?}")),
                    };
                    let c = b.ins().icmp(cc, x, y);
                    b.ins().uextend(types::I64, c)
                }
                ValueShape::Narrow(kind) => {
                    let target = if binary_can_fault(*op, shape, None) {
                        arith_target(b)
                    } else {
                        dummy_fault
                    };
                    let res = crate::cranelift_jit::lower_narrow_binary(b, *op, *kind, x, y, target)?;
                    if b.func.dfg.value_type(res) == types::I64 {
                        res
                    } else {
                        b.ins().uextend(types::I64, res)
                    }
                }
                _ => {
                    let signed = matches!(shape, ValueShape::I64);
                    let rhs_const = const_rhs(*right);
                    let target = if binary_can_fault(*op, shape, rhs_const) {
                        arith_target(b)
                    } else {
                        dummy_fault
                    };
                    let res = crate::cranelift_jit::lower_int_binary(
                        b,
                        *op,
                        signed,
                        x,
                        y,
                        rhs_const,
                        target,
                    )?;
                    if b.func.dfg.value_type(res) == types::I64 {
                        res
                    } else {
                        b.ins().uextend(types::I64, res)
                    }
                }
            };
            (*dest, v)
        }
        Op::Test { dest, source, variant } | Op::Extract { dest, source, variant }
            if aggregate::sum_view(&f.kinds[source.0]).is_some() => {
            #[cfg(test)]
            count_hit(b, ctx, record_read);
            let offset = view_index() * size_of::<ReadView>();
            let tag = at(b, ctx.views, types::I64, offset + std::mem::offset_of!(WordSum, tag));
            let matches = b.ins().icmp_imm(IntCC::Equal, tag, aggregate::tag(*variant));
            let bits = if matches!(op, Op::Test { .. }) {
                b.ins().uextend(types::I64, matches)
            } else {
                let ok = b.create_block();
                let retry = b.create_block();
                b.ins().brif(matches, ok, &[], retry, &[]);
                b.switch_to_block(ok);
                fault = Some(OpFault::SideExit(retry));
                at(b, ctx.views, types::I64, offset + std::mem::offset_of!(WordSum, bits))
            };
            (*dest, bits)
        }
        Op::Len { dest, source } if ctx.live_reads[dest.0] => {
            let slot = b.ins().iadd_imm(ctx.words, (source.0 * size_of::<Option<Value>>()) as i64);
            let func = b.ins().iconst(ctx.ptr, lookup::current_len as *const () as usize as i64);
            let call = b.ins().call_indirect(ctx.map_len_sig, func, &[slot]);
            let len = b.inst_results(call)[0];
            let missing = b.ins().icmp_imm(IntCC::Equal, len, -1);
            let failed = b.create_block();
            let ok = b.create_block();
            b.ins().brif(missing, failed, &[], ok, &[]);
            b.switch_to_block(ok);
            fault = Some(OpFault::SideExit(failed));
            (*dest, len)
        }
        Op::Len { dest, .. } | Op::Capacity { dest, .. } | Op::Test { dest, .. } | Op::Extract { dest, .. } => {
            #[cfg(test)]
            if !matches!(op, Op::Len { .. }) { count_hit(b, ctx, record_read); }
            let vi = view_index();
            let off = (vi * std::mem::size_of::<ReadView>() + std::mem::offset_of!(BufferView, len)) as i32;
            let len = b.ins().load(types::I64, MemFlags::trusted(), ctx.views, off);
            (*dest, len)
        }
        Op::Index { dest, source, index } if ctx.live_reads[dest.0] => {
            let index = read(b, *index);
            let (bits, failed) = transfer::read_index(b, ctx, *source, index, Payload::from_shape(&f.kinds[dest.0]).unwrap());
            fault = Some(OpFault::SideExit(failed));
            (*dest, bits)
        }
        Op::Index { dest, source, index } => {
            let vi = view_index();
            let base_off = (vi * std::mem::size_of::<ReadView>()) as i32;
            let data_ptr = b.ins().load(
                ctx.ptr,
                MemFlags::trusted(),
                ctx.views,
                base_off + std::mem::offset_of!(BufferView, ptr) as i32,
            );
            let len = b.ins().load(
                types::I64,
                MemFlags::trusted(),
                ctx.views,
                base_off + std::mem::offset_of!(BufferView, len) as i32,
            );
            let idx = read(b, *index);
            // Unsigned comparison catches both negative i64 indices and idx >= len.
            let oob = b.ins().icmp(IntCC::UnsignedGreaterThanOrEqual, idx, len);
            let side_exit = b.create_block();
            let in_bounds = b.create_block();
            b.ins().brif(oob, side_exit, &[], in_bounds, &[]);
            b.switch_to_block(in_bounds);
            fault = Some(OpFault::SideExit(side_exit));
            #[cfg(test)]
            count_hit(b, ctx, test_record_index_hit);
            let val = match &f.kinds[source.0] {
                ValueShape::Binary => {
                    let elem_ptr = b.ins().iadd(data_ptr, idx);
                    let byte = b.ins().load(types::I8, MemFlags::trusted(), elem_ptr, 0);
                    b.ins().uextend(types::I64, byte)
                }
                _ => {
                    let payload = Payload::from_shape(&f.kinds[dest.0]).expect("verified scalar element");
                    let stride = b.ins().imul_imm(idx, std::mem::size_of::<Value>() as i64);
                    let elem_ptr = b.ins().iadd(data_ptr, stride);
                    payload.load(b, elem_ptr, payload.value_offset() as i32)
                }
            };
            (*dest, val)
        }
        Op::Field { dest, index, source } => {
            let vi = ctx.specs.iter().position(|s| s.reg == *source && matches!(s.kind, ViewKind::RecordTarget(_) | ViewKind::FlatRecord { .. } | ViewKind::RecordFields)).expect("record view");
            let base_off = (vi * std::mem::size_of::<ReadView>()) as i32;
            let data_ptr = b.ins().load(
                ctx.ptr,
                MemFlags::trusted(),
                ctx.views,
                base_off + std::mem::offset_of!(BufferView, ptr) as i32,
            );
            let payload = Payload::from_shape(&f.kinds[dest.0]).expect("verified scalar field");
            let byte_off = (*index * std::mem::size_of::<Value>() + payload.value_offset()) as i32;
            let val = payload.load(b, data_ptr, byte_off);
            (*dest, val)
        }
        _ => unreachable!(),
    };
    Ok((dest, val, fault))
}

fn emit_phis(
    b: &mut FunctionBuilder,
    f: &Function,
    phis: &[Op],
    predecessor: Variable,
    words: V,
    slot: &impl Fn(Reg) -> Slot,
) -> Result<(), String> {
    if phis.is_empty() {
        return Ok(());
    }
    let prev = b.use_var(predecessor);
    let mut staged = Vec::with_capacity(phis.len());
    for op in phis {
        if !is_scalar_phi(f, op) {
            continue;
        }
        let Op::Phi { dest, sources } = op else { unreachable!() };
        let Some((_, first)) = sources.first() else {
            return Err("empty verified Phi".into());
        };
        // Untaken edges may refer to still-uninitialized registers. Only the
        // selected payload is read, after the predecessor's validity check.
        let mut address = b.ins().iadd_imm(words, i64::from(slot(*first).offset));
        for (pred, src) in &sources[1..] {
            let other = b.ins().iadd_imm(words, i64::from(slot(*src).offset));
            let selected = b.ins().icmp_imm(IntCC::Equal, prev, pred.0 as i64);
            address = b.ins().select(selected, other, address);
        }
        staged.push((*dest, slot(*dest).kind.load(b, address, 0)));
    }
    for (dest, val) in staged {
        store(b, words, slot(dest), val);
    }
    Ok(())
}

fn masks(regs: impl Iterator<Item = Reg>, indices: &[Option<usize>]) -> Vec<(usize, u64)> {
    let mut groups = std::collections::BTreeMap::new();
    for reg in regs {
        let index = indices[reg.0].unwrap();
        *groups.entry(index / 64).or_default() |= 1u64 << (index % 64);
    }
    groups.into_iter().collect()
}

fn available(b: &mut FunctionBuilder, present: &[V], group: usize, mask: u64) -> V {
    let has = b.ins().band_imm(present[group], mask as i64);
    b.ins().icmp_imm(IntCC::Equal, has, mask as i64)
}

impl Plan {
    /// Compile-time eligibility for handing a generic cursor back to Scalar.
    /// Runtime validation still owns all register/view safety checks.
    pub(super) fn can_resume(&self, block: usize, op: Option<usize>) -> bool {
        self.blocks.get(block).and_then(Option::as_ref).is_some_and(|plan|
            op.is_none_or(|pc| plan.managed_sites.binary_search(&pc).is_err()))
    }

    pub(super) fn prepare(f: &Function, reductions: &[u64], helpers: Option<&HashMap<String, Arc<Function>>>, vectors: Option<&celc_mir::vector_liveness::VectorPlan>) -> Option<Self> {
        if f.blocks.iter().any(|b| {
            b.fault_target.is_some()
                || b.operations.iter().any(|op| {
                    matches!(op, Op::Call { name, .. } | Op::CallUnit { name, .. } if celc_mir::nested::exc_intrinsic_signature(name).is_some())
                })
        }) {
            return None;
        }
        if f.blocks.len() > 128 || f.blocks.iter().map(|b| b.operations.len()).sum::<usize>() > 1024
        {
            if crate::jit_fuel::diag_enabled() {
                let total_ops: usize = f.blocks.iter().map(|b| b.operations.len()).sum();
                eprintln!(
                    "[cel-jit-diag] scalar-kernel skipped fn={}: size limit exceeded (blocks={}, ops={total_ops})",
                    f.name,
                    f.blocks.len()
                );
            }
            return None;
        }
        let mut leaves = HashMap::new();
        let mut updates = HashMap::new();
        let mut built_capacities = vec![None; f.kinds.len()];
        let mut row_widths = vec![None; f.kinds.len()];
        let mut writes = vec![0u128; f.kinds.len()];
        for (i, block) in f.blocks.iter().enumerate() {
            for (n, op) in block.operations.iter().enumerate() {
                if let Op::Record { dest, fields } = op {
                    if record::flat_width(&f.kinds[dest.0]).is_some() {
                        // Run the same collector once during planning. Its spare slots
                        // are observable in the register cost and in the caller's fuel.
                        built_capacities[dest.0] = Some(crate::resumable_values::record_fields(fields, |_| Ok(Value::U64(0))).unwrap().capacity());
                    }
                }
                if let (Op::Index { dest, .. }, Some(width)) = (op, record::width(f, op)) { row_widths[dest.0] = Some(width); }
                if let Op::Call { name, .. } = op {
                    if celc_async_mir::owned::table_point_callee(name).is_none()
                        && !celc_async_mir::owned::is_direct_local_op(name)
                        && celc_async_mir::owned::inline_packet4_callee(name).is_none()
                        && celc_async_mir::owned::inline_proc_callee(name).is_none()
                        && !leaves.contains_key(name) && !celc_mir::codecs::is_builtin(name)
                        && !crate::cranelift_jit::is_host_call(name) && crate::nif::parse_nif_callee(name).is_none()
                    {
                        if let Some(body) = helpers.and_then(|table| table.get(name)) {
                            if crate::cranelift_jit::inline_scalar_leaf(body) {
                                leaves.insert(name.clone(), InlineLeaf::Scalar(body.clone()));
                            } else if aggregate::supported(body) {
                                leaves.insert(name.clone(), InlineLeaf::Aggregate(body.clone()));
                            }
                        }
                    }
                }
                if let Some(update) = Update::prepare(f, vectors, i, n, op) {
                    let reg = update.transfer.source;
                    if update.transfer.writes_map() || matches!(&f.kinds[reg.0], ValueShape::Vector(inner) | ValueShape::Array(inner, _) | ValueShape::Slice(inner) if matches!(**inner, ValueShape::U64 | ValueShape::I64 | ValueShape::Bool)) {
                        writes[reg.0] |= 1 << i;
                        writes[update.transfer.dest.0] |= 1 << i;
                    }
                    updates.insert((i,n),update);
                }
            }
        }
        let live_reads = transfer::live_reads(f, &writes);
        // Every Field on the same SSA record uses one base pointer. Constructors,
        // row projection and inline consumers also require the full typed layout.
        let mut full_records = vec![None; f.kinds.len()];
        let mut field_reads = vec![Vec::new(); f.kinds.len()];
        for op in f.blocks.iter().flat_map(|block| &block.operations) {
            let reg = match op {
                Op::Field { source, index, dest } => {
                    if let Some(payload) = Payload::from_shape(&f.kinds[dest.0]) {
                        let check = (*index, payload);
                        if !field_reads[source.0].contains(&check) { field_reads[source.0].push(check); }
                    }
                    continue;
                }
                Op::Index { dest, .. } if row_widths[dest.0].is_some() => *dest,
                Op::Record { dest, .. } if built_capacities[dest.0].is_some() => *dest,
                Op::VecPush { value, .. } if record::flat_width(&f.kinds[value.0]).is_some() => *value,
                Op::Call { name, args, .. } if matches!(leaves.get(name), Some(InlineLeaf::Aggregate(_)))
                    && record::flat_width(&f.kinds[args[0].0]).is_some() => args[0],
                _ => continue,
            };
            full_records[reg.0] = Some(record::view(&f.kinds[reg.0], reg, row_widths[reg.0].is_some(), built_capacities[reg.0]).kind);
        }
        let mut send_sites = HashMap::new();
        for (block, body) in f.blocks.iter().enumerate() {
            for (index, op) in body.operations.iter().enumerate() {
                if let Some((name, args)) = scalar_send(f, op, &row_widths) {
                    let move_mask = vectors.as_ref().map_or(0u64, |v| v.call_move_mask(block, index));
                    send_sites.insert((block, index), Box::new(DirectSendSite { name: name.into(), args: args.into(), move_mask }));
                }
            }
        }
        let special = |i, n, op: &Op| match op {
            Op::Call { name, .. } => leaves.contains_key(name),
            Op::CallUnit { .. } => send_sites.contains_key(&(i, n)),
            Op::Record { dest, .. } => record::flat_width(&f.kinds[dest.0]).is_some(),
            Op::MapGet { .. } => lookup::supported(f, op),
            Op::Index { dest, .. } => row_widths[dest.0].is_some(),
            _ => updates.contains_key(&(i,n)),
        };
        let has_send = f.blocks.iter().flat_map(|block| &block.operations).any(direct_send);
        // Materialize non-scalar send arguments and perform the mailbox effect
        // at their original sites, with the ordinary host's budgets and faults.
        let managed = |op: &Op| match op {
            Op::Record { dest, .. } => record::flat_width(&f.kinds[dest.0]).is_none() && (has_send || crate::jit_fuel::fixed_instruction(f, op)),
            Op::Const { .. } | Op::Clone { .. } | Op::WithField { .. } => has_send && !supported_op(f, op),
            Op::Call { name, .. } => !celc_async_mir::owned::is_direct_local_op(name) && celc_async_mir::owned::inline_packet4_callee(name).is_none() && celc_async_mir::owned::inline_proc_callee(name).is_none() && helpers.is_some_and(|table| table.contains_key(name)) && !leaves.contains_key(name),
            _ => direct_send(op) && scalar_send(f, op, &row_widths).is_none(),
        };
        let admitted = |i,n,op: &Op| managed(op) || special(i,n,op) || supported_op(f,op) || matches!(op, Op::Phi { dest, .. } if vectors.is_some() && is_view_container(&f.kinds[dest.0]));
        let mut back = false;
        let mut next_label = 0;
        let mut registers = Vec::new();
        let mut indices = vec![None; f.kinds.len()];
        let mut views: Vec<ViewSpec> = Vec::new();
        let mut blocks: Vec<_> = f
            .blocks
            .iter()
            .enumerate()
            .map(|(index, block)| {
                let (condition, backedge) = match block.exit.as_ref()? {
                    Exit::Jump(t) => (None, t.0 <= index),
                    Exit::Branch { condition, yes, no } => {
                        (Some(*condition), yes.0 <= index || no.0 <= index)
                    }
                    _ => return None,
                };
                if !block.operations.iter().enumerate().all(|(pc, op)| admitted(index,pc,op)) { return None; }
                let managed_sites: Vec<_> = block.operations.iter().enumerate()
                    .filter_map(|(pc, op)| managed(op).then_some(pc)).collect();
                let precise = !managed_sites.is_empty() || block.operations.iter().enumerate().any(|(pc,op)|special(index,pc,op));
                let used = || {
                    block
                        .operations
                        .iter()
                        .filter(|op| !has_send || !managed(op))
                        .flat_map(|op| scalar_regs_of(f, op))
                        .chain(condition)
                };
                if !used().all(|reg| Payload::from_shape(&f.kinds[reg.0]).is_some()) {
                    return None;
                }
                let phis = block
                    .operations
                    .iter()
                    .take_while(|op| matches!(op, Op::Phi { .. }))
                    .count();
                if !managed_sites.is_empty() && managed_sites.len() == block.operations.len() - phis {
                    return None;
                }
                // For any invariant container Phi (`a_loop = Phi((pre, a0), (latch, a_loop))`),
                // intersect the predecessors where `src == dest` (no-op self-edges).
                let mut view_phi_preds: Option<Vec<usize>> = None;
                for op in &block.operations[..phis] {
                    if is_scalar_phi(f, op) {
                        continue;
                    }
                    let Op::Phi { dest, sources } = op else { unreachable!() };
                    let self_preds: Vec<usize> = sources
                        .iter()
                        .filter_map(|(pred, src)| (src == dest).then_some(pred.0))
                        .collect();
                    match &mut view_phi_preds {
                        None => view_phi_preds = Some(self_preds),
                        Some(existing) => existing.retain(|p| self_preds.contains(p)),
                    }
                }
                if vectors.is_none() && view_phi_preds.as_ref().is_some_and(Vec::is_empty) {
                    return None;
                }
                // Register any read-only container views used by Len / Index / Field.
                let mut required_views = 0u64;
                let original_len = views.len();
                for op in &block.operations {
                    if matches!(*op, Op::Index { dest, .. } | Op::Len { dest, .. } if live_reads[dest.0]) { continue; }
                    let row = match *op {
                        Op::Index { dest, .. } => Some(dest),
                        Op::Field { source, .. } => Some(source),
                        _ => None,
                    };
                    let target = row.and_then(|reg| Some(ViewSpec { reg, kind: ViewKind::RecordTarget(row_widths[reg.0]?) }));
                    let extra_views = match op {
                        Op::MapGet { dest, .. } => vec![ViewSpec { reg: *dest, kind: ViewKind::WordOption(aggregate::option_is_bool(&f.kinds[dest.0])) }],
                        Op::Record { dest, .. } if !managed(op) => vec![record::view(&f.kinds[dest.0], *dest, false, built_capacities[dest.0])],
                        Op::VecPush { value, .. } if record::flat_width(&f.kinds[value.0]).is_some() =>
                            vec![record::view(&f.kinds[value.0], *value, row_widths[value.0].is_some(), built_capacities[value.0])],
                        Op::Call { dest, name, args } if !managed(op) => match &leaves[name] {
                            InlineLeaf::Aggregate(body) => aggregate::views(body, args[0], *dest, row_widths[args[0].0], built_capacities[args[0].0]),
                            InlineLeaf::Scalar(_) => Vec::new(),
                        },
                        _ => Vec::new(),
                    };
                    for mut spec in ViewSpec::for_op(f, op).into_iter().chain(target).chain(extra_views) {
                        if spec.kind == ViewKind::RecordFields {
                            spec.kind = full_records[spec.reg.0].unwrap_or(ViewKind::RecordFields);
                        }
                        let vi = views.iter().position(|v| *v == spec).unwrap_or_else(|| {
                            views.push(spec);
                            views.len() - 1
                        });
                        if vi >= 64 { views.truncate(original_len); return None; }
                        required_views |= 1u64 << vi;
                    }
                }
                back |= backedge;
                for reg in used() {
                    indices[reg.0].get_or_insert_with(|| {
                        let kind = Payload::from_shape(&f.kinds[reg.0]).unwrap();
                        registers.push(Register { id: reg, kind, literal: None });
                        registers.len() - 1
                    });
                }
                let required = masks(
                    block.operations.iter().flat_map(|op| {
                        defined_register_iter(op)
                            .filter(|r| Payload::from_shape(&f.kinds[r.0]).is_some())
                    })
                        .chain(block.operations[phis..].iter().filter(|op| !has_send || !managed(op)).flat_map(|op| scalar_regs_of(f, op)))
                        .chain(condition),
                    &indices,
                );
                let mut incoming = std::collections::BTreeMap::<usize, Vec<Reg>>::new();
                for op in &block.operations[..phis] {
                    if !is_scalar_phi(f, op) {
                        continue;
                    }
                    let Op::Phi { sources, .. } = op else { unreachable!() };
                    for (pred, source) in sources {
                        incoming.entry(pred.0).or_default().push(*source);
                    }
                }
                let phi_inputs = incoming.into_iter()
                    .map(|(pred, regs)| (pred, masks(regs.into_iter(), &indices))).collect();
                let entry = next_label;
                next_label += (block.operations.len() - phis + 2) as u32;
                let dynamic_entry = block.operations[..phis].iter().any(|op| !crate::jit_fuel::fixed_instruction(f, op));
                Some(LoopBlock {
                    managed_sites,
                    required,
                    required_views,
                    reachable_views: required_views,
                    entry_needs_credit: reductions[index] != 0 || dynamic_entry,
                    entry_cost: crate::jit_fuel::Reduction { base: reductions[index], extra: if dynamic_entry { crate::jit_fuel::ExtraCost::Operands } else { crate::jit_fuel::ExtraCost::None } },
                    precise: precise || dynamic_entry && reductions[index] == 0,
                    view_phi_preds,
                    phi_inputs,
                    moves: Vec::new(),
                    phis,
                    entry,
                })
            })
            .collect();
        let mut moved_by_write = vec![false; f.kinds.len()];
        for update in updates.values() {
            let transfer = &update.transfer;
            if transfer.writes_map() || transfer.inserts() || transfer.pushes_record().is_some() {
                moved_by_write[transfer.source.0] = true;
                moved_by_write[transfer.dest.0] = true;
            }
        }
        for (i, plan) in blocks.iter_mut().enumerate() {
            if let Some(block) = plan {
                if let Some(vectors) = vectors {
                    block.moves = transfer::phi_moves(f, i, block, vectors, &views, &moved_by_write);
                    block.precise |= !block.moves.is_empty();
                }
            }
        }
        // Compute reachable views per eligible block so entering a pure-scalar loop
        // never validates views used only by an earlier, unreachable loop.
        for start_idx in 0..blocks.len() {
            if blocks[start_idx].is_none() {
                continue;
            }
            let mut visited = vec![false; blocks.len()];
            let mut stack = vec![start_idx];
            visited[start_idx] = true;
            let mut mask = 0u64;
            while let Some(cur) = stack.pop() {
                let Some(plan) = &blocks[cur] else { continue };
                mask |= plan.required_views;
                let succs = match f.blocks[cur].exit {
                    Some(Exit::Jump(t)) => [Some(t.0), None],
                    Some(Exit::Branch { yes, no, .. }) => [Some(yes.0), Some(no.0)],
                    _ => [None, None],
                };
                for s in succs.into_iter().flatten() {
                    if blocks[s].is_some() && !std::mem::replace(&mut visited[s], true) {
                        stack.push(s);
                    }
                }
            }
            blocks[start_idx].as_mut().unwrap().reachable_views = mask;
        }
        if !back || blocks.iter().all(Option::is_none) {
            if crate::jit_fuel::diag_enabled() {
                for reason in explain_skip(f, admitted) {
                    eprintln!("[cel-jit-diag] scalar-kernel skipped fn={}: {reason}", f.name);
                }
            }
            return None;
        }
        updates.retain(|(i,_),_|blocks[*i].is_some());
        for update in updates.values_mut() { update.transfer.plan_views(&views); }
        // Verified MIR gives every register a single definition. A validated
        // literal slot will keep the same bits throughout a native invocation.
        for op in f.blocks.iter().flat_map(|b| &b.operations) {
            if let Op::Const { dest, value } = op {
                if let Some(i) = indices[dest.0] { registers[i].literal = literal_bits(value); }
            }
        }
        let slots: Vec<_> = registers.iter().map(|r| r.kind.slot(r.id, r.literal)).collect::<Option<_>>()?;
        let field_checks = views.iter().map(|spec| match spec.kind {
            ViewKind::RecordTarget(_) | ViewKind::FlatRecord { .. } => {
                let ValueShape::Struct { fields, .. } = &f.kinds[spec.reg.0] else { unreachable!() };
                fields.iter().enumerate().map(|(i, (_, s))| (i, Payload::from_shape(s).unwrap())).collect()
            }
            ViewKind::RecordFields => std::mem::take(&mut field_reads[spec.reg.0]).into_boxed_slice(),
            _ => Box::default(),
        }).collect();
        Some(Self {
            field_checks,
            live_reads,
            updates,
            leaves,
            send_sites: {
                let mut send_sites = send_sites;
                for site in send_sites.values_mut() {
                    if site.move_mask != 0 {
                        let mut filtered = site.move_mask;
                        for (i, &reg) in site.args.iter().enumerate() {
                            if i < 64 && (filtered & (1u64 << i)) != 0
                                && (views.iter().any(|v| v.reg == reg) || Payload::from_shape(&f.kinds[reg.0]).is_some())
                            {
                                filtered &= !(1u64 << i);
                            }
                        }
                        site.move_mask = filtered;
                    }
                }
                send_sites
            },
            blocks,
            registers,
            indices,
            slots,
            views,
        })
    }

    pub(super) fn define(
        &self,
        module: &mut JITModule,
        f: &Function,
        reductions: &[u64],
    ) -> Result<FuncId, String> {
        let blocks = &self.blocks;
        let registers = &self.registers;
        let indices = &self.indices;
        let slots = &self.slots;
        let ptr = module.target_config().pointer_type();
        let mut entry_sig = module.make_signature();
        entry_sig
            .params
            .extend([AbiParam::new(ptr), AbiParam::new(types::I32)]);
        entry_sig.returns.push(AbiParam::new(types::I32));
        let id = module
            .declare_function("cel_actor_scalar", Linkage::Local, &entry_sig)
            .map_err(|e| e.to_string())?;
        let mut policy_sig = module.make_signature();
        policy_sig.params.extend([
            AbiParam::new(ptr),
            AbiParam::new(types::I64),
            AbiParam::new(types::I64),
        ]);
        policy_sig.returns.push(AbiParam::new(types::I32));
        let mut frem_f32_sig_def = module.make_signature();
        frem_f32_sig_def.params.extend([AbiParam::new(types::F32), AbiParam::new(types::F32)]);
        frem_f32_sig_def.returns.push(AbiParam::new(types::F32));
        let mut frem_f64_sig_def = module.make_signature();
        frem_f64_sig_def.params.extend([AbiParam::new(types::F64), AbiParam::new(types::F64)]);
        frem_f64_sig_def.returns.push(AbiParam::new(types::F64));
        #[cfg(test)]
        let index_hit_sig_def = module.make_signature();
        let mut map_len_signature = module.make_signature();
        map_len_signature.params.push(AbiParam::new(ptr));
        map_len_signature.returns.push(AbiParam::new(types::I64));
        let mut indexed_signature = module.make_signature();
        let mut leaf_signature = module.make_signature();
        leaf_signature.params.extend([ptr, types::I64].map(AbiParam::new));
        leaf_signature.returns.push(AbiParam::new(types::I32));
        indexed_signature.params.extend([ptr, types::I64].map(AbiParam::new));
        indexed_signature.returns.push(AbiParam::new(ptr));
        let mut record_signature = module.make_signature();
        record_signature.params.extend([ptr, ptr, types::I64].map(AbiParam::new));
        record_signature.returns.push(AbiParam::new(ptr));
        let mut lookup_signature = module.make_signature();
        lookup_signature.params.extend([ptr, types::I32, types::I64, types::I32, types::I32, types::I32, types::I64].map(AbiParam::new));
        lookup_signature.returns.push(AbiParam::new(types::I64));
        let mut transfer_signature = module.make_signature();
        transfer_signature.params.extend([ptr, ptr, types::I32, types::I64].map(AbiParam::new));
        transfer_signature.returns.push(AbiParam::new(types::I64));
        let mut send_signature = module.make_signature();
        send_signature.params.extend([ptr, ptr].map(AbiParam::new));
        send_signature.returns.push(AbiParam::new(types::I32));
        let mut ctx = module.make_context();
        ctx.func.signature = entry_sig;
        let mut bc = FunctionBuilderContext::new();
        let mut b = FunctionBuilder::new(&mut ctx.func, &mut bc);
        let sig = b.import_signature(policy_sig);
        let send_sig = b.import_signature(send_signature);
        let frem_f32_sig = b.import_signature(frem_f32_sig_def);
        let frem_f64_sig = b.import_signature(frem_f64_sig_def);
        #[cfg(test)]
        let index_hit_sig = b.import_signature(index_hit_sig_def);
        let entry = b.create_block();
        b.append_block_params_for_function_params(entry);
        b.switch_to_block(entry);
        let state = b.block_params(entry)[0];
        let start = b.block_params(entry)[1];
        let done = b.create_block();
        b.append_block_param(done, types::I32);
        let fuel = Variable::from_u32(0);
        b.declare_var(fuel, types::I64);
        let quantum = Variable::from_u32(1);
        b.declare_var(quantum, types::I32);
        let init = at(
            &mut b,
            state,
            types::I64,
            std::mem::offset_of!(Window, remaining),
        );
        b.def_var(fuel, init);
        let init = at(
            &mut b,
            state,
            types::I32,
            std::mem::offset_of!(Window, quantum),
        );
        b.def_var(quantum, init);
        let checked = at(
            &mut b,
            state,
            types::I32,
            std::mem::offset_of!(Window, checked),
        );
        let bulk = at(&mut b, state, types::I8, std::mem::offset_of!(Window, bulk));
        let cancel = at(&mut b, state, ptr, std::mem::offset_of!(Window, cancel));
        let zero = b.ins().iconst(types::I32, 0);
        // Keep the logical PC and peak input class in SSA across native edges.
        // The host only observes them when the kernel returns.
        let predecessor = Variable::from_u32(2);
        let current = Variable::from_u32(3);
        let touched = Variable::from_u32(4);
        for (var, offset) in [
            (predecessor, std::mem::offset_of!(Window, prev)),
            (current, std::mem::offset_of!(Window, block)),
        ] {
            b.declare_var(var, types::I32);
            let value = at(&mut b, state, types::I32, offset);
            b.def_var(var, value);
        }
        b.declare_var(touched, types::I32);
        b.def_var(touched, zero);
        let words = at(&mut b, state, ptr, std::mem::offset_of!(Window, registers));
        let views_ptr = at(&mut b, state, ptr, std::mem::offset_of!(Window, views));
        let views_present = at(&mut b, state, types::I64, std::mem::offset_of!(Window, views_present));
        let emit_ctx = EmitCtx {
            ptr,
            views: views_ptr,
            specs: &self.views,
            words,
            live_reads: &self.live_reads,
            map_len_sig: b.import_signature(map_len_signature),
            indexed_sig: b.import_signature(indexed_signature),
            record_sig: b.import_signature(record_signature),
            leaf_sig: b.import_signature(leaf_signature),
            transfer_sig: b.import_signature(transfer_signature),
            lookup_sig: b.import_signature(lookup_signature),
            frem_f32_sig,
            frem_f64_sig,
            #[cfg(test)]
            index_hit_sig,
        };
        let slot = |reg: Reg| slots[indices[reg.0].expect("verified word register")];
        let mask_base = at(&mut b, state, ptr, std::mem::offset_of!(Window, present));
        let present: Vec<_> = (0..registers.len().div_ceil(64))
            .map(|i| at(&mut b, mask_base, types::I64, i * 8))
            .collect();
        let mut all_initialized = b.ins().iconst(types::I8, 1);
        for (group, &bits) in present.iter().enumerate() {
            let width = (registers.len() - group * 64).min(64);
            let full = u64::MAX >> (64 - width);
            let complete = b.ins().icmp_imm(IntCC::Equal, bits, full as i64);
            all_initialized = b.ins().band(all_initialized, complete);
        }
        let policy = b
            .ins()
            .iconst(ptr, check_policy as *const () as usize as i64);
        let met = Meter {
            state,
            policy,
            sig,
            cancel,
            shared_failed: at(&mut b, state, ptr, std::mem::offset_of!(Window, shared_failed)),
            fuel,
            quantum,
            touched,
            done,
        };
        let stop = b.create_block();
        let labels: Vec<_> = blocks
            .iter()
            .map(|plan| {
                if plan.is_some() {
                    b.create_block()
                } else {
                    stop
                }
            })
            .collect();
        let mut dispatch = Switch::new();
        let mut resumes = Vec::with_capacity(blocks.len());
        for (i, plan) in blocks.iter().enumerate() {
            let mut ops = Vec::new();
            if let Some(plan) = plan {
                dispatch.set_entry(u128::from(plan.entry), labels[i]);
                for (off, _) in (plan.phis..=f.blocks[i].operations.len()).enumerate() {
                    let label = b.create_block();
                    dispatch.set_entry(u128::from(plan.entry) + 1 + off as u128, label);
                    ops.push(label);
                }
            }
            resumes.push(ops);
        }
        let stable = at(&mut b, state, types::I8, std::mem::offset_of!(Window, stable));
        dispatch.emit(&mut b, start, stop);
        let validated_blocks: Vec<_> = blocks
            .iter()
            .map(|plan| plan.is_some().then(|| b.create_block()))
            .collect();
        let file = RegisterFile { base: words, slots, indices };
        let batches = BatchEmitter { f, plans: blocks, file, meter: &met, reductions, cancel, emit_ctx };
        let precise = funded::emit(&mut b, &batches, &labels, &validated_blocks, predecessor, current, stable, bulk, &present)?;
        for (i, (plan, block)) in blocks.iter().zip(&f.blocks).enumerate() {
            let Some(plan) = plan else { continue };
            b.switch_to_block(precise[i]);
            let validated = validated_blocks[i].unwrap();
            if plan.entry_needs_credit && reductions[i] == 0 {
                let q = b.use_var(quantum);
                let credited = b.create_block();
                b.ins().brif(q, credited, &[], stop, &[]);
                b.switch_to_block(credited);
            }
            // Check container views and invariant view-Phi self-edges BEFORE the
            // `all_initialized` scalar fast-path so no branch can bypass them.
            if plan.required_views != 0 {
                let have = b.ins().band_imm(views_present, plan.required_views as i64);
                let ok = b.ins().icmp_imm(IntCC::Equal, have, plan.required_views as i64);
                let enter = b.create_block();
                b.ins().brif(ok, enter, &[], stop, &[]);
                b.switch_to_block(enter);
            }
            if let Some(preds) = &plan.view_phi_preds {
                let prev = b.use_var(predecessor);
                let mut pred_ok = b.ins().iconst(types::I8, 0);
                for pred in preds.iter().copied().chain(plan.moves.iter().map(|(p,_)| *p)) {
                    let matches = b.ins().icmp_imm(IntCC::Equal, prev, pred as i64);
                    pred_ok = b.ins().bor(pred_ok, matches);
                }
                let enter = b.create_block();
                b.ins().brif(pred_ok, enter, &[], stop, &[]);
                b.switch_to_block(enter);
            }
            if !plan.phi_inputs.is_empty() {
                let partial = b.create_block();
                b.ins().brif(all_initialized, validated, &[], partial, &[]);
                b.switch_to_block(partial);
            }
            for &(group, mask) in &plan.required {
                let stable = available(&mut b, &present, group, mask);
                let enter = b.create_block();
                b.ins().brif(stable, enter, &[], stop, &[]);
                b.switch_to_block(enter);
            }
            if !plan.phi_inputs.is_empty() {
                let prev = b.use_var(predecessor);
                let mut valid = b.ins().iconst(types::I8, 0);
                for (pred, groups) in &plan.phi_inputs {
                    let mut edge = b.ins().icmp_imm(IntCC::Equal, prev, *pred as i64);
                    for &(group, bits) in groups {
                        let initialized = available(&mut b, &present, group, bits);
                        edge = b.ins().band(edge, initialized);
                    }
                    valid = b.ins().bor(valid, edge);
                }
                b.ins().brif(valid, validated, &[], stop, &[]);
            } else {
                b.ins().jump(validated, &[]);
            }
            b.switch_to_block(validated);
            let entry_work = reductions[i];
            let ops = &block.operations[plan.phis..];
            let branch = b.create_block();
            let mut arithmetic_faults = Vec::new();
            // A fully funded block can keep its scalar temporaries in registers.
            // Shared fuel and deadlines still use the original entry policy and
            // a failed charge cannot enter the batch or change local credit.
            if !plan.precise && ops.len() <= 32 {
                let q = b.use_var(quantum);
                let q64 = b.ins().uextend(types::I64, q);
                let rem = b.use_var(fuel);
                let avail = b.ins().umin(rem, q64);
                let enough = b.ins().icmp_imm(IntCC::UnsignedGreaterThanOrEqual, avail, entry_work as i64);
                let enough = if block.operations.len() <= 32 { enough } else { b.ins().band(enough, bulk) };
                let cancelled = b.ins().atomic_load(types::I8, MemFlags::trusted(), cancel);
                let failed = b.ins().atomic_load(types::I8, MemFlags::trusted(), met.shared_failed);
                let interrupted = b.ins().bor(cancelled, failed);
                let fast = b.ins().band_not(enough, interrupted);
                let batch = b.create_block();
                let slow = b.create_block();
                b.ins().brif(fast, batch, &[], slow, &[]);
                b.switch_to_block(batch);
                let external = b.ins().icmp_imm(IntCC::Equal, bulk, 0);
                let peak = b.ins().iconst(types::I32, 3);
                b.def_var(touched, peak);
                met.check_policy(&mut b, external, None, entry_work);
                emit_phis(&mut b, f, &block.operations[..plan.phis], predecessor, words, &slot)?;
                let cache = Cache::Local(vec![None; slots.len()]);
                batches.emit(&mut b, i, cache, Charge::default(), None)?.debit(&mut b, &met);
                b.ins().jump(branch, &[]);
                b.switch_to_block(slow);
            }
            let after_entry = b.create_block();
            for (pred, transfer) in &plan.moves {
                let prev = b.use_var(predecessor);
                let matched = b.ins().icmp_imm(IntCC::Equal, prev, *pred as i64);
                let take = b.create_block();
                let next = b.create_block();
                b.ins().brif(matched, take, &[], next, &[]);
                b.switch_to_block(take);
                transfer.emit(&mut b, &met, &emit_ctx, None);
                b.ins().jump(after_entry, &[]);
                b.switch_to_block(next);
            }
            met.charge(&mut b, None, entry_work, 3, Some(checked));
            b.ins().jump(after_entry, &[]);
            b.switch_to_block(after_entry);
            emit_phis(&mut b, f, &block.operations[..plan.phis], predecessor, words, &slot)?;
            for (n, op) in block.operations.iter().enumerate() {
                if matches!(op, Op::Phi { .. }) {
                    continue;
                }
                let resume = resumes[i][n - plan.phis];
                b.ins().jump(resume, &[]);
                b.switch_to_block(resume);
                let update = self.updates.get(&(i, n));
                if let Some(update) = update.filter(|u| u.native(&self.views)) {
                    update.transfer.emit(&mut b, &met, &emit_ctx, Some(n));
                    continue;
                }
                if update.is_some() || plan.managed_sites.binary_search(&n).is_ok() {
                    met.position(&mut b, Some(n));
                    let ready = b.ins().iconst(types::I32, i64::from(READY));
                    b.ins().jump(done, &[ready]);
                    let next = b.create_block();
                    b.switch_to_block(next);
                    continue;
                }
                if let Some(site) = self.send_sites.get(&(i, n)) {
                    met.charge(&mut b, Some(n), 1, 0, Some(checked));
                    let data = b.ins().iconst(ptr, site.as_ref() as *const DirectSendSite as usize as i64);
                    let callback = b.ins().iconst(ptr, deliver_scalar_send as *const () as usize as i64);
                    let call = b.ins().call_indirect(send_sig, callback, &[state, data]);
                    let failed = b.inst_results(call)[0];
                    let error = b.create_block();
                    let next = b.create_block();
                    b.ins().brif(failed, error, &[], next, &[]);
                    b.switch_to_block(error);
                    met.position(&mut b, Some(n));
                    let control = b.ins().iconst(types::I32, i64::from(CONTROL));
                    b.ins().jump(done, &[control]);
                    b.switch_to_block(next);
                    continue;
                }
                if let Op::Call { dest, name, args } = op {
                    let extra = crate::jit_fuel::ExtraCost::for_operation(f, op, true);
                    let bits = match &self.leaves[name] {
                        InlineLeaf::Aggregate(body) => aggregate::emit(
                            &mut b, body, args[0], *dest, extra, &met, &emit_ctx, cancel, bulk, n,
                        )?,
                        InlineLeaf::Scalar(body) => Some(leaf::emit(
                            &mut b, body, args, extra, &met, &emit_ctx, cancel, bulk, n, |b, r| word(b, words, slot(r)),
                        )?),
                    };
                    if let Some(bits) = bits { store(&mut b, words, slot(*dest), bits); }
                    continue;
                }
                if let Op::MapGet { source, key, dest } = op {
                    let key = word(&mut b, words, slot(*key));
                    let is_bool = aggregate::option_is_bool(&f.kinds[dest.0]);
                    lookup::emit(&mut b, &met, &emit_ctx, *source, key, *dest, is_bool, n);
                    continue;
                }
                if let Op::Record { dest, fields } = op {
                    met.charge(&mut b, Some(n), 0, 0, (n != 0 && n % 32 == 0).then_some(checked));
                    record::construct(&mut b, &emit_ctx, &met, *dest, fields, &slot);
                    continue;
                }
                let inputs = match op {
                    Op::Binary { .. } | Op::Equal { .. } => 2,
                    Op::Test { source, .. } | Op::Extract { source, .. } if aggregate::word_result(&f.kinds[source.0]) => 2,
                    _ => 1,
                };
                if let Op::Test { source, .. } | Op::Extract { source, .. } = op {
                    if aggregate::word_option(&f.kinds[source.0]) {
                        let costs = at(&mut b, state, ptr, std::mem::offset_of!(Window, costs));
                        let bytes = at(&mut b, costs, ptr, source.0 * size_of::<usize>());
                        let old = at(&mut b, state, ptr, std::mem::offset_of!(Window, input_peak));
                        let peak = b.ins().umax(old, bytes);
                        set(&mut b, state, peak, std::mem::offset_of!(Window, input_peak));
                    }
                }
                // Poll cancellation on entry, resume and at least every 32 ops.
                let check = (n != 0 && n % 32 == 0).then_some(checked);
                met.charge(&mut b, Some(n), 0, inputs as i64, check);
                if let Some(width) = record::width(f, op) {
                    let failed = record::emit(&mut b, op, width, &emit_ctx, |b, r| word(b, words, slot(r)));
                    arithmetic_faults.push((OpFault::SideExit(failed), n));
                    continue;
                }
                let (dest, value, fault) = emit_word_op(
                    &mut b,
                    f,
                    op,
                    stop,
                    &emit_ctx,
                    |b, reg| word(b, words, slot(reg)),
                    |_| None,
                )?;
                store(&mut b, words, slot(dest), value);
                if let Some(fault) = fault {
                    arithmetic_faults.push((fault, n));
                }
            }
            let resume = *resumes[i].last().unwrap();
            b.ins().jump(resume, &[]);
            b.switch_to_block(resume);
            met.charge(&mut b, Some(block.operations.len()), 0, 3, None);
            b.ins().jump(branch, &[]);
            b.switch_to_block(branch);
            let pred = b.ins().iconst(types::I32, i as i64);
            b.def_var(predecessor, pred);
            match block.exit.as_ref().unwrap() {
                Exit::Jump(t) => {
                    let target = b.ins().iconst(types::I32, t.0 as i64);
                    b.def_var(current, target);
                    b.ins().jump(labels[t.0], &[]);
                }
                Exit::Branch { condition, yes, no } => {
                    let test = word(&mut b, words, slot(*condition));
                    let y = b.ins().iconst(types::I32, yes.0 as i64);
                    let n = b.ins().iconst(types::I32, no.0 as i64);
                    let target = b.ins().select(test, y, n);
                    b.def_var(current, target);
                    b.ins().brif(test, labels[yes.0], &[], labels[no.0], &[]);
                }
                _ => unreachable!(),
            }
            for (fault, n) in arithmetic_faults {
                let (block, exit_code) = match fault {
                    OpFault::Arithmetic(blk) => (blk, ARITHMETIC),
                    OpFault::SideExit(blk) => (blk, READY),
                };
                b.switch_to_block(block);
                b.set_cold_block(block);
                met.position(&mut b, Some(n));
                let code = b.ins().iconst(types::I32, i64::from(exit_code));
                b.ins().jump(done, &[code]);
            }
        }
        b.switch_to_block(stop);
        let result = b.ins().iconst(types::I32, i64::from(READY));
        b.ins().jump(done, &[result]);
        b.switch_to_block(done);
        let result = b.block_params(done)[0];
        for (var, offset) in [
            (predecessor, std::mem::offset_of!(Window, prev)),
            (current, std::mem::offset_of!(Window, block)),
            (touched, std::mem::offset_of!(Window, touched)),
        ] {
            let value = b.use_var(var);
            set(&mut b, state, value, offset);
        }
        let q = b.use_var(quantum);
        let rem = b.use_var(fuel);
        set(&mut b, state, q, std::mem::offset_of!(Window, quantum));
        set(&mut b, state, rem, std::mem::offset_of!(Window, remaining));
        b.ins().return_(&[result]);
        b.seal_all_blocks();
        b.finalize();
        module
            .define_function(id, &mut ctx)
            .map_err(|e| format!("compile scalar {}: {e}", f.name))?;
        Ok(id)
    }

    pub(super) fn finish(self, module: &JITModule, id: FuncId) -> Kernel {
        let entry =
            unsafe { std::mem::transmute::<*const u8, Entry>(module.get_finalized_function(id)) };
        let mut masks = vec![0u64; self.indices.len()];
        for (i, spec) in self.views.iter().enumerate() { masks[spec.reg.0] |= 1 << i; }
        let row_targets = self.views.iter().enumerate().filter(|(_, v)| matches!(v.kind, ViewKind::RecordTarget(_))).fold(0, |mask, (i, _)| mask | (1 << i));
        Kernel {
            field_checks: self.field_checks,
            row_targets,
            updates: self.updates,
            send_sites: self.send_sites,
            masks: masks.into(),
            blocks: self.blocks,
            registers: self.registers.into(),
            views: self.views.into(),
            entry,
        }
    }
}
impl Kernel {
    pub(crate) fn run(
        &self,
        frame: &mut FrameMachine,
        options: &mut Options,
        send_host: Option<&dyn crate::owned_async::DirectSendHost>,
        ancestor: usize,
        parent_depth: usize,
        q: &mut u32,
        stats: &mut Stats,
    ) -> Result<(), Error> {
        loop {
            match self.run_window(
                &mut frame.machine,
                &mut frame.validated,
                options,
                send_host,
                ancestor,
                parent_depth,
                q,
                stats,
            ) {
                Ok(true) => continue,
                result => break result.map(|_| ()),
            }
        }
    }

    /// Execute a synchronous resumable frame through the compiled scalar loop
    /// kernel in bounded reduction chunks.
    pub(crate) fn run_sync(
        &self,
        machine: &mut Machine,
        validated: &mut Option<Validated>,
        options: &Options,
        ancestor: usize,
        parent_depth: usize,
        stats: &mut Stats,
    ) -> Result<(), Error> {
        const SYNC_CHUNK: u32 = 65_536;
        loop {
            let mut q = SYNC_CHUNK;
            let before_fuel = stats.fuel_used;
            match self.run_window(
                machine,
                validated,
                options,
                None,
                ancestor,
                parent_depth,
                &mut q,
                stats,
            )? {
                true => continue,
                false if q == 0 && stats.fuel_used > before_fuel => continue,
                false => return Ok(()),
            }
        }
    }

    fn run_window(
        &self,
        m: &mut Machine,
        validated: &mut Option<Validated>,
        options: &Options,
        send_host: Option<&dyn crate::owned_async::DirectSendHost>,
        ancestor: usize,
        parent_depth: usize,
        q: &mut u32,
        stats: &mut Stats,
    ) -> Result<bool, Error> {
        let Some(start) = &self.blocks[m.cursor.block] else { return Ok(false) };
        if !start.accepts_cursor(m.cursor, *q) || (m.cursor.entered && start.managed_sites.binary_search(&m.cursor.next_op).is_ok()) {
            return Ok(false);
        }
        let live = m.live_register_bytes()?;
        if live < 2 * std::mem::size_of::<Value>() {
            return Ok(false);
        }
        let memory = m
            .managed_memory_bytes()?
            .checked_add(ancestor)
            .and_then(|base| base.checked_add(live.checked_mul(4)?))
            .ok_or(Error::MemoryExceeded)?;
        if memory > options.max_memory_bytes {
            return Ok(false);
        }
        let external =
            options.cancel.is_some() || options.deadline.is_some() || options.shared.is_some();
        if validated.as_ref().is_none_or(|checked| !Arc::ptr_eq(&checked.layout, &self.registers)) {
            let Some((present, _stable, literals_ok)) = ValidSlots::check_detailed(&self.registers, &m.registers) else { return Ok(false) };
            *validated = Some(Validated {
                layout: self.registers.clone(),
                present,
                literals_ok,
            });
        }
        let depth = parent_depth + m.call_depth();
        let base = memory - 4 * live;
        let leaf_room = if depth < options.max_depth {
            options.max_memory_bytes - base
        } else { 0 };
        let budget = m.memory.as_mut().expect("metered frame");
        let costs = budget.costs.as_mut_ptr();
        let cache = &mut budget.views;
        if cache.as_ref().is_none_or(|vc| !Arc::ptr_eq(&vc.layout, &self.views)) {
            *cache = Some(ViewCache {
                layout: self.views.clone(), masks: self.masks.clone(),
                views_checked: 0, views_present: 0, sequence_proofs: Vec::new(),
            });
        }
        let checked = validated.as_ref().unwrap();
        let present = checked.present.as_slice();
        let view_cache = cache.as_mut().unwrap();
        #[cfg(test)] test_counters::MAX_VIEWS.set(test_counters::MAX_VIEWS.get().max(self.views.len()));
        // Only active slots can be read by a block or materialized on exit.
        // Populate those slots without clearing the whole array on each slice.
        let mut views_inline = [std::mem::MaybeUninit::<ReadView>::uninit(); 8];
        let mut views_heap = Vec::new();
        static NEVER_CANCELLED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        let shared_failed = options
            .shared
            .as_deref()
            .map_or(&NEVER_CANCELLED, crate::owned_async::SharedBudget::failed_flag)
            .as_ptr();
        loop {
            if options
                .deadline
                .is_some_and(|deadline| std::time::Instant::now() >= deadline)
            {
                return Err(Error::DeadlineExceeded);
            }
            let start = m.cursor;
            let Some(plan) = &self.blocks[start.block] else {
                return Ok(false);
            };
            if plan.required.iter().any(|&(group, mask)| present[group] & mask != mask) {
                return Ok(false);
            }
            // Lazily validate ONLY views actually required by `start.block`, so
            // untaken branches never scan containers they do not read.
            let need_views = plan.required_views & !view_cache.views_checked;
            if need_views != 0 {
                let Some(newly_present) = validate_views_mask(view_cache, &self.field_checks, &m.registers, need_views) else {
                    return Ok(false);
                };
                view_cache.views_checked |= need_views;
                view_cache.views_present |= newly_present;
            }
            if view_cache.views_present & plan.required_views != plan.required_views {
                return Ok(false);
            }
            let active_views = plan.reachable_views & view_cache.views_present;
            let views_ptr = if active_views == 0 {
                std::ptr::null_mut()
            } else if self.views.len() <= views_inline.len() {
                let mut bits = active_views;
                while bits != 0 {
                    let idx = bits.trailing_zeros() as usize;
                    bits &= bits - 1;
                    views_inline[idx].write(read_view(&self.views[idx], &mut m.registers));
                }
                views_inline.as_mut_ptr().cast::<ReadView>()
            } else {
                #[cfg(test)] if views_heap.capacity() == 0 { test_counters::VIEW_ALLOCS.set(test_counters::VIEW_ALLOCS.get()+1); }
                views_heap.resize(self.views.len(), ReadView::EMPTY);
                let mut bits = active_views;
                while bits != 0 {
                    let idx = bits.trailing_zeros() as usize;
                    bits &= bits - 1;
                    views_heap[idx] = read_view(&self.views[idx], &mut m.registers);
                }
                views_heap.as_mut_ptr()
            };
            let all_reachable_views =
                (view_cache.views_present & plan.reachable_views) == plan.reachable_views;
            let mut window = Window {
                cancel: options.cancel.as_deref().unwrap_or(&NEVER_CANCELLED).as_ptr(),
                shared_failed,
                registers: m.registers.as_mut_ptr(),
                sequence_proofs: &mut view_cache.sequence_proofs,
                present: present.as_ptr(),
                views: views_ptr,
                views_present: active_views,
                remaining: u64::MAX,
                quantum: *q,
                block: start.block as u32,
                next_op: 0,
                prev: start.predecessor.map_or(u32::MAX, |i| i as u32),
                entered: 0,
                touched: 0,
                checked: u32::from(external),
                bulk: u8::from(!external),
                stable: u8::from(checked.literals_ok && all_reachable_views),
                base_bytes: base,
                past_peak: 0,
                had_leaf: false,
                invalidated_views: 0,
                costs,
                live_bytes: live,
                slots: m.registers.len(),
                input_peak: 0,
                leaf_room: leaf_room as u64,
                dirty_sums: 0,
                leaf_peak: 0,
                options,
                send_host,
                error: None,
            };
            let label = if start.entered {
                plan.entry + 1 + (start.next_op - plan.phis) as u32
            } else {
                plan.entry
            };
            let result = unsafe { (self.entry)(&mut window, label) };
            // A projected row aliases its source only inside this native window.
            // Materialize the final row before any observable continuation or fault.
            let mut rows = active_views & self.row_targets;
            while rows != 0 {
                let i = rows.trailing_zeros() as usize;
                rows &= rows - 1;
                let Some(Value::Record(fields)) = &mut m.registers[self.views[i].reg.0] else { unreachable!() };
                let src = unsafe { (*views_ptr.add(i)).buffer.ptr.cast::<Value>() };
                if src != fields.as_ptr() {
                    // row_fields verified the complete scalar representation and width.
                    unsafe { std::ptr::copy_nonoverlapping(src, fields.as_mut_ptr(), fields.len()) };
                }
            }
            let mut dirty = window.dirty_sums;
            while dirty != 0 {
                let i = dirty.trailing_zeros() as usize;
                dirty &= dirty - 1;
                let result = unsafe { (*views_ptr.add(i)).sum };
                let slot = &mut m.registers[self.views[i].reg.0];
                if let ViewKind::WordOption(is_bool) = self.views[i].kind {
                    #[cfg(test)]
                    test_counters::OPTION_WRITES.set(test_counters::OPTION_WRITES.get()+1);
                    let val = if is_bool { Value::Bool(result.bits != 0) } else { Value::U64(result.bits) };
                    match (result.tag, slot.as_mut()) {
                        (0, _) => *slot = Some(Value::None),
                        (_, Some(Value::Some(inner))) => **inner = val,
                        _ => *slot = Some(Value::Some(Box::new(val))),
                    }
                    continue;
                }
                #[cfg(test)]
                test_counters::RESULT_WRITEBACKS.set(test_counters::RESULT_WRITEBACKS.get() + 1);
                let Some(Value::Ok(mut payload) | Value::Err(mut payload)) = slot.take() else { unreachable!() };
                *payload = Value::U64(result.bits);
                *slot = Some(if result.tag == 0 { Value::Ok(payload) } else { Value::Err(payload) });
            }
            window.finish_epoch();
            stats.peak_memory_bytes = stats.peak_memory_bytes.max(window.past_peak);
            if window.had_leaf { stats.max_depth = stats.max_depth.max(depth + 1); }
            budget.live = window.live_bytes;
            view_cache.views_checked &= !window.invalidated_views;
            view_cache.views_present &= !window.invalidated_views;
            let used = u64::MAX - window.remaining;
            stats.fuel_used = stats.fuel_used.saturating_add(used);
            stats.steps = stats.steps.saturating_add(used);
            *q = window.quantum;
            m.cursor = Cursor {
                block: window.block as usize,
                next_op: window.next_op as usize,
                entered: window.entered != 0,
                predecessor: (window.prev != u32::MAX).then_some(window.prev as usize),
            };
            #[cfg(test)]
            if start != m.cursor && m.function.blocks[start.block].operations.iter().any(direct_send) {
                test_counters::SEND_BLOCKS.set(test_counters::SEND_BLOCKS.get() + 1);
            }
            match result {
                READY => {
                    // If we paused solely because the next block needs a view
                    // that hasn't been lazily validated yet, validate it and
                    // continue directly inside the scalar kernel.
                    if !m.cursor.entered {
                        if let Some(next_plan) = &self.blocks[m.cursor.block] {
                            if (next_plan.required_views & !view_cache.views_checked) != 0 && next_plan.accepts_cursor(m.cursor, *q) {
                                if window.live_bytes != live { return Ok(true); }
                                continue;
                            }
                        }
                    }
                    return Ok(false);
                }
                REBASE => {
                    #[cfg(test)] test_counters::REBASES.set(test_counters::REBASES.get()+1);
                    let update = &self.updates[&(m.cursor.block, m.cursor.next_op - 1)];
                    view_cache.invalidate(update.transfer.source);
                    view_cache.invalidate(update.transfer.dest);
                    return Ok(true);
                }
                ARITHMETIC => return Err(Error::Machine(Fault::Arithmetic)),
                _ => {
                    return Err(window
                        .error
                        .unwrap_or(Error::Plan("invalid scalar native exit".into())));
                }
            }
        }
    }
}
