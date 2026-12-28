//! Execution image for closed, verified scalar call graphs. All slot and
//! target operands are resolved during preparation. Logical costs still refer
//! to the original MIR, so the choice of physical frame layout is invisible.
use super::{
    add, print_bytes, CallTarget, Engine, Error, Frame, Options, Outcome, PreparedFunction, Print,
    Stats,
};
use crate::eval_bundles::{ScalarOp, MAX_BUNDLE};
use crate::eval_flow::STAGED_SLOTS;
use crate::eval_scalars::ScalarKind;
use crate::{checked_integer_binary, float_binary, Fault};
use std::{collections::VecDeque, mem::size_of};
use celc_mir::{
    nested::{Binary, Exit, Op, Reg},
    sum_layout::{SumVariant, Value, ValueShape},
    vector_liveness::Transfer,
};
use celc_parser::bitwise::Bitwise;

#[path = "eval_bytecode/records.rs"]
mod records;
use records::{Layout, RecordBuffer, Row, Stored, ROW_BYTES};

const VALUE_BYTES: usize = size_of::<Value>();
const MAX_CACHED_ROWS: usize = 2_048;
const SPANS_PER_CHECK: usize = 32;
const WIDE_SPANS_PER_CHECK: usize = 256;
const CONTROL_STEP_INTERVAL: u64 = 256;
const SIMPLE_ENTRY: u32 = 0;
const OWNED_ENTRY: u32 = 1 << 31;

#[derive(Clone, Copy)]
enum Math {
    Const,
    I64(Binary),
    AddU64,
    SubU64,
    MulU64,
    DivU64,
    RemU64,
    AndU64,
    XorU64,
    OrU64,
    ShlU64,
    ShrU64,
    LtU64,
    LeU64,
    GtU64,
    GeU64,
    NeU64,
    F32(Binary),
    F64(Binary),
    FloatEqual(ScalarKind),
    Equal(bool),
    Negate,
    Xor,
    Not,
    /// Read a struct field into a scalar register in place. Leaving the span
    /// used to cost more than the read itself, and every record accumulator
    /// loop paid it once per iteration.
    Field(ScalarKind),
    PackRecord,
    RecordWord,
    IndexRecord,
    /// Compare a sum value's variant tag without materialising a `Bool` value.
    IsVariant,
    /// Sequence length straight into a `u64` register.
    Length,
    /// Read one sequence element into a scalar register in place.
    IndexSeq(ScalarKind),
    /// Unwrap a sum payload into a scalar register in place.
    ExtractSum(ScalarKind),
}

impl Math {
    fn unsigned(op: Binary) -> Self {
        // Select the final operation at load time. A typed unsigned word
        // needs one dispatch regardless of which binary operation it encodes.
        match op {
            Binary::Add => Self::AddU64,
            Binary::Subtract => Self::SubU64,
            Binary::Multiply => Self::MulU64,
            Binary::Divide => Self::DivU64,
            Binary::Remainder => Self::RemU64,
            Binary::Bits(Bitwise::And) => Self::AndU64,
            Binary::Bits(Bitwise::Xor) => Self::XorU64,
            Binary::Bits(Bitwise::Or) => Self::OrU64,
            Binary::Bits(Bitwise::Left) => Self::ShlU64,
            Binary::Bits(Bitwise::Right) => Self::ShrU64,
            Binary::Less => Self::LtU64,
            Binary::LessEqual => Self::LeU64,
            Binary::Greater => Self::GtU64,
            Binary::GreaterEqual => Self::GeU64,
            Binary::NotEqual => Self::NeU64,
        }
    }
}

#[derive(Clone, Copy)]
struct Instruction {
    op: Math,
    dest: u16,
    left: u16,
    right: u16,
}

const _: () = assert!(size_of::<Instruction>() == 8);

impl Instruction {
    fn encode(op: ScalarOp, constants: &mut Vec<u64>) -> Option<Self> {
        let mut constant = |bits| {
            let index = u16::try_from(constants.len()).ok()?;
            constants.push(bits);
            Some(Reg(index.into()))
        };
        let zero = Reg(0);
        let (op, dest, left, right) = match op {
            ScalarOp::Const(dest, bits) => (Math::Const, dest, constant(bits)?, zero),
            ScalarOp::Signed(dest, op, a, b) => (Math::I64(op), dest, a, b),
            ScalarOp::Unsigned(dest, op, a, b) => (Math::unsigned(op), dest, a, b),
            ScalarOp::Float32(dest, op, a, b) => (Math::F32(op), dest, a, b),
            ScalarOp::Float64(dest, op, a, b) => (Math::F64(op), dest, a, b),
            ScalarOp::FloatEqual(dest, a, b, kind) => (Math::FloatEqual(kind), dest, a, b),
            ScalarOp::Equal(dest, a, b, equal) => (Math::Equal(equal), dest, a, b),
            ScalarOp::Negate(dest, a) => (Math::Negate, dest, a, zero),
            ScalarOp::XorMask(dest, a, bits) => (Math::Xor, dest, a, constant(bits)?),
            ScalarOp::Not(dest, a) => (Math::Not, dest, a, zero),
            ScalarOp::Index(..) | ScalarOp::Len(..) => return None,
        };
        Some(Self {
            op,
            dest: dest.0.try_into().ok()?,
            left: left.0.try_into().ok()?,
            right: right.0.try_into().ok()?,
        })
    }

    fn cost(self) -> Cost {
        match self.op {
            // Inline aggregate reads bill exactly what the slow path billed,
            // so moving them into the span leaves fuel and steps identical.
            Math::Field(_) | Math::RecordWord | Math::IsVariant | Math::Length => Cost::preflight(1, 0),
            Math::PackRecord => Cost { fuel: 1 + u64::from(self.right), scratch: 0 },
            Math::IndexRecord => Cost { fuel: 2, scratch: 0 },
            Math::IndexSeq(_) => Cost::preflight(2, VALUE_BYTES),
            Math::ExtractSum(_) => Cost::preflight(1, VALUE_BYTES),
            Math::Const | Math::Negate | Math::Xor | Math::Not => {
                Cost::preflight(1, 8 * VALUE_BYTES)
            }
            _ => Cost::preflight(2, 8 * VALUE_BYTES),
        }
    }

    // Keep the numeric handler in the dispatch loop. An out-of-line call
    // saves registers and reloads the window and constant pool for each word.
    #[inline(always)]
    fn execute(self, slots: &mut [u64], code: &Code, values: &mut [SlotState]) -> Result<(), Step> {
        let word = |reg: u16| slots[usize::from(reg)];
        let a = self.left;
        let b = self.right;
        let bits = match self.op {
            Math::Const => code.constants[usize::from(a)],
            Math::I64(op) => checked_integer_binary!(
                op,
                word(a) as i64,
                word(b) as i64,
                |n| n as u64,
                u64::from
            )
            .ok_or(Step::Arithmetic)?,
            Math::AddU64 => word(a).checked_add(word(b)).ok_or(Step::Arithmetic)?,
            Math::SubU64 => word(a).checked_sub(word(b)).ok_or(Step::Arithmetic)?,
            Math::MulU64 => word(a).checked_mul(word(b)).ok_or(Step::Arithmetic)?,
            Math::DivU64 => word(a).checked_div(word(b)).ok_or(Step::Arithmetic)?,
            Math::RemU64 => word(a).checked_rem(word(b)).ok_or(Step::Arithmetic)?,
            Math::AndU64 => word(a) & word(b),
            Math::XorU64 => word(a) ^ word(b),
            Math::OrU64 => word(a) | word(b),
            Math::ShlU64 => word(a)
                .checked_shl(u32::try_from(word(b)).map_err(|_| Step::Arithmetic)?)
                .ok_or(Step::Arithmetic)?,
            Math::ShrU64 => word(a)
                .checked_shr(u32::try_from(word(b)).map_err(|_| Step::Arithmetic)?)
                .ok_or(Step::Arithmetic)?,
            Math::LtU64 => u64::from(word(a) < word(b)),
            Math::LeU64 => u64::from(word(a) <= word(b)),
            Math::GtU64 => u64::from(word(a) > word(b)),
            Math::GeU64 => u64::from(word(a) >= word(b)),
            Math::NeU64 => u64::from(word(a) != word(b)),
            Math::F32(op) => float_binary!(
                op,
                f32::from_bits(word(a) as u32),
                f32::from_bits(word(b) as u32),
                |n: f32| u64::from(n.to_bits()),
                u64::from
            ),
            Math::F64(op) => float_binary!(
                op,
                f64::from_bits(word(a)),
                f64::from_bits(word(b)),
                f64::to_bits,
                u64::from
            ),
            Math::FloatEqual(kind) => {
                let equal = match kind {
                    ScalarKind::F32 => {
                        f32::from_bits(word(a) as u32) == f32::from_bits(word(b) as u32)
                    }
                    ScalarKind::F64 => f64::from_bits(word(a)) == f64::from_bits(word(b)),
                    _ => return Err(Step::Arithmetic),
                };
                u64::from(equal)
            }
            Math::Equal(equal) => u64::from((word(a) == word(b)) == equal),
            Math::Negate => (word(a) as i64)
                .checked_neg()
                .ok_or(Step::Arithmetic)? as u64,
            Math::Xor => word(a) ^ code.constants[usize::from(b)],
            Math::Not => word(a) ^ 1,
            // Inline aggregate reads: `a` is a value-file slot, `b` a field
            // index, an encoded variant tag or a scalar index register, and
            // the destination kind is baked into the opcode at compile time.
            Math::Field(kind) => kind
                .bits(field_of(values, a, usize::from(b))?)
                .ok_or(Step::Arithmetic)?,
            Math::PackRecord => {
                let first = usize::from(a);
                let mut row = Row::default();
                for (word_slot, &field) in row.iter_mut().zip(&code.fields[first..first + usize::from(b)]) {
                    *word_slot = word(field);
                }
                values[usize::from(self.dest)].write_row(row);
                return Ok(());
            }
            Math::RecordWord => match stored(values, a)? {
                Stored::Record(row) => row[usize::from(b)],
                _ => return Err(Step::Missing),
            },
            Math::IndexRecord => {
                let Stored::Records(buffer) = stored(values, a)? else {
                    return Err(Step::Missing);
                };
                let position = usize::try_from(word(b)).map_err(|_| Step::Bounds)?;
                let row = *buffer.rows.get(position).ok_or(Step::Bounds)?;
                values[usize::from(self.dest)].write_row(row);
                return Ok(());
            }
            Math::IsVariant => u64::from(variant_code_of(values, a) == Some(b)),
            Math::Length => length_of(values, a)?,
            Math::IndexSeq(kind) => {
                let position = usize::try_from(word(b)).map_err(|_| Step::Bounds)?;
                kind.bits(sequence_at(values, a, position)?)
                    .ok_or(Step::Arithmetic)?
            }
            Math::ExtractSum(kind) => kind
                .bits(payload_of(values, a, b)?)
                .ok_or(Step::Arithmetic)?,
        };
        slots[usize::from(self.dest)] = bits;
        Ok(())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Step {
    /// Checked arithmetic overflowed or a word operand was malformed.
    Arithmetic,
    /// A sequence index ran past the end of its elements.
    Bounds,
    /// The value carried a different variant than the one being extracted.
    Variant,
    /// A verified invariant broke: the plan, not the program, is wrong.
    Missing,
}

impl Step {
    fn error(self) -> Error {
        match self {
            Self::Arithmetic => Error::Runtime(Fault::Arithmetic),
            Self::Bounds => Error::InvalidValue("sequence index out of bounds".into()),
            Self::Variant => Error::Runtime(Fault::WrongVariant),
            Self::Missing => Error::InvalidPlan("owned register unavailable".into()),
        }
    }
}

#[derive(Clone, Copy, Default)]
struct Cost {
    fuel: u64,
    scratch: usize,
}

impl Cost {
    const fn preflight(inputs: usize, growth: usize) -> Self {
        Self {
            fuel: 4 * inputs as u64 + 1,
            scratch: 4 * inputs * VALUE_BYTES + growth,
        }
    }

    fn then(self, next: Self) -> Self {
        Self {
            fuel: self.fuel + next.fuel,
            scratch: self.scratch.max(next.scratch),
        }
    }
}

#[derive(Clone, Copy)]
struct Edge {
    span: u32,
    entry: u32,
}

struct Entry {
    cost: Cost,
    copies: Box<[(u16, u16)]>,
    /// Owned (non-copy) registers merged on this edge, resolved through the
    /// same ownership plan the MIR interpreter uses, so a loop that carries a
    /// `Vec`, `Binary` or record does not have to leave the fast engine.
    owned: Box<[(u16, u16, Transfer)]>,
    stages: bool,
    owned_stages: bool,
}

impl Entry {
    fn apply(&self, words: &mut [u64]) {
        if self.stages {
            // Flow only admits parallel copies that fit in its fixed staging area.
            let mut previous = [0; STAGED_SLOTS];
            for (old, &(from, _)) in previous.iter_mut().zip(&self.copies) {
                *old = words[usize::from(from)];
            }
            for (old, &(_, to)) in previous.into_iter().zip(&self.copies) {
                words[usize::from(to)] = old;
            }
        } else {
            for &(from, to) in &self.copies {
                words[usize::from(to)] = words[usize::from(from)];
            }
        }
    }
}

struct Call {
    function: usize,
    /// Scalar arguments, copied word to word.
    arguments: Box<[(u16, u16)]>,
    /// Aggregate arguments, cloned value to value.
    values: Box<[(u16, u16)]>,
    destination: Option<(u16, bool)>,
    cost: Cost,
}

/// A value-register operation. These are the only instructions that read or
/// write an owned aggregate, so they terminate a scalar span and run on the
/// slow path exactly like a call or a print.
#[derive(Clone, Copy)]
enum AggregateOp {
    Record { dest: u16, first: u32, count: u16 },
    Field { dest: u16, source: u16, index: u16 },
    WithField { dest: u16, source: u16, index: u16, value: u16 },
    Make { dest: u16, variant: SumVariant, payload: Option<u16> },
    Test { dest: u16, source: u16, variant: SumVariant },
    Extract { dest: u16, source: u16, variant: SumVariant },
    VecNew { dest: u16, capacity: u16, maximum: usize },
    /// `moved` marks the amortized append whose source is dead afterwards, so
    /// the elements vector is taken instead of copied.
    VecPush { dest: u16, source: u16, value: u16, maximum: usize, moved: bool },
    Clone { dest: u16, source: u16, moved: bool },
    Index { dest: u16, source: u16, index: u16 },
    Len { dest: u16, source: u16 },
}

#[derive(Clone, Copy)]
enum Action {
    Continue,
    Jump(Edge),
    Branch(u16, [Edge; 2]),
    Call(u32),
    Print(Print, ScalarKind, u16),
    Aggregate(u32),
    Return(Option<u16>),
    Trap,
    /// Publish the batch before continuing or moving owned Phi values.
    Reenter,
}

impl Action {
    fn branch_cost(self) -> Option<Cost> {
        match self {
            Self::Jump(_) => Some(Cost::preflight(0, 0)),
            Self::Branch(..) => Some(Cost::preflight(1, 0)),
            _ => None,
        }
    }
}

struct Span {
    start: u32,
    count: u8,
    steps: u8,
    cost: Cost,
    action: Action,
}

impl Span {
    fn new(start: usize, instructions: &[Instruction], action: Action) -> Self {
        let words = &instructions[start..];
        let costs = words.iter().copied().map(Instruction::cost);
        let cost = costs
            .chain(action.branch_cost())
            .fold(Cost::default(), Cost::then);
        Self {
            start: start as u32,
            count: words.len() as u8,
            steps: words.len() as u8 + u8::from(action.branch_cost().is_some()),
            cost,
            action,
        }
    }
}

/// One owned slot of a frame's value register file.
#[derive(Default, Clone)]
struct SlotState {
    value: Option<Stored>,
    /// Logical bytes this slot currently owns, so an overwrite can be
    /// refunded without walking the old value tree.
    bytes: usize,
}

impl SlotState {
    fn write_row(&mut self, row: Row) {
        debug_assert_eq!(self.bytes, 0);
        self.value = Some(Stored::Record(row));
    }
}

/// What the entry function hands back to the host.
#[derive(Clone, Copy)]
enum Reply {
    Unit,
    Scalar(ScalarKind),
    Owned,
}

pub(super) struct Code {
    instructions: Box<[Instruction]>,
    constants: Box<[u64]>,
    spans: Box<[Span]>,
    entries: Box<[Entry]>,
    batch_cost: Cost,
    wide_batch_fuel: u64,
    calls: Box<[Call]>,
    aggregates: Box<[AggregateOp]>,
    /// Physical slots of `Record` operands, shared by every construction site.
    fields: Box<[u16]>,
    parameters: Box<[(u16, Option<ScalarKind>)]>,
    /// Slot kind per physical register: `Some` is a word, `None` owns a value.
    kinds: Box<[Option<ScalarKind>]>,
    shapes: Box<[Option<ValueShape>]>,
    layouts: Box<[Layout]>,
    reply: Reply,
    /// Whether any register of this frame owns a value. Pure scalar frames
    /// leave the value arena untouched, which keeps calls as cheap as before.
    owns_values: bool,
    register_count: usize,
    bytes: usize,
}

fn frame_bytes(function: &super::Function) -> Result<usize, Error> {
    let bytes = Frame::storage(function)?;
    if function.kinds.iter().all(|shape| ScalarKind::of(shape).is_some()) {
        return Ok(bytes);
    }
    let extra = size_of::<SlotState>() + size_of::<u64>()
        - size_of::<Option<Value>>() - size_of::<super::RegisterSlot>();
    add(bytes, function.kinds.len() * extra)
}

fn slot(function: &PreparedFunction, reg: Reg) -> u16 {
    // Verified MIR has at most 16,384 registers. Match the regular VM's
    // decision to use identity slots when the scalar coalescer is inactive.
    let physical = if function.bundles.is_some() {
        function.registers.get(reg)
    } else {
        reg
    };
    physical.0 as u16
}

fn schedule(ops: &mut Vec<AggregateOp>, op: AggregateOp) -> Option<Action> {
    let index = u32::try_from(ops.len()).ok()?;
    ops.push(op);
    Some(Action::Aggregate(index))
}

/// Append one word to the open span, closing it at the bundle limit.
fn push_instruction(
    instructions: &mut Vec<Instruction>,
    spans: &mut Vec<Span>,
    start: &mut usize,
    instruction: Instruction,
) {
    if instructions.len() - *start == MAX_BUNDLE {
        spans.push(Span::new(*start, instructions, Action::Continue));
        *start = instructions.len();
    }
    instructions.push(instruction);
}

impl Code {
    fn compile(prepared: &PreparedFunction, all: &[PreparedFunction]) -> Option<Self> {
        let function = &prepared.function;
        // A Phi merges owned registers through the same plan the MIR
        // interpreter uses, so carrying a Vec, Binary or record across a loop
        // no longer forces the whole function back to MIR.
        if function.blocks.iter().any(|b| b.fault_target.is_some()) {
            return None;
        }
        if !function.blocks.is_empty()
            && matches!(function.blocks[0].operations.first(), Some(Op::Phi { .. }))
        {
            return None;
        }
        // Slot kind per physical register. `Some` reads and writes a word in
        // the scalar window, `None` owns a value in the frame's value file.
        let mut kinds: Vec<Option<ScalarKind>> = vec![None; function.kinds.len()];
        let mut shapes: Vec<Option<ValueShape>> = vec![None; function.kinds.len()];
        for (reg, shape) in function.kinds.iter().enumerate() {
            let physical = usize::from(slot(prepared, Reg(reg)));
            kinds[physical] = ScalarKind::of(shape);
            shapes[physical] = Some(shape.clone());
        }
        let layouts: Vec<_> = shapes.iter()
            .map(|shape| shape.as_ref().map_or(Layout::Generic, Layout::of))
            .collect();
        let identity = Default::default();
        let registers = if prepared.bundles.is_some() {
            &prepared.registers
        } else {
            &identity
        };
        let mut instructions = Vec::new();
        let mut constants = Vec::new();
        let mut spans = Vec::new();
        let mut calls = Vec::new();
        let mut aggregates = Vec::new();
        let mut fields = Vec::new();
        let mut block_starts = Vec::with_capacity(function.blocks.len());
        let mut entries = vec![Entry {
            cost: Cost::default(),
            copies: Box::default(),
            owned: Box::default(),
            stages: false,
            owned_stages: false,
        }];
        for (block_id, block) in function.blocks.iter().enumerate() {
            block_starts.push(spans.len() as u32);
            let mut start = instructions.len();
            for (index, op) in block.operations.iter().enumerate() {
                let action = match op {
                    Op::Phi { .. } => continue,
                    Op::Call { args, .. } | Op::CallUnit { args, .. } => {
                        match prepared.calls[block_id][index]? {
                            CallTarget::Function(id) => {
                                let callee = &all[id];
                                let destination = match op {
                                    Op::Call { dest, .. } => {
                                        let target = slot(prepared, *dest);
                                        Some((target, kinds[usize::from(target)].is_some()))
                                    }
                                    _ => None,
                                };
                                let mut words = Vec::new();
                                let mut owned = Vec::new();
                                for (&from, &to) in args.iter().zip(&callee.function.parameters) {
                                    let target = slot(callee, to);
                                    match ScalarKind::of(&callee.function.kinds[to.0]) {
                                        Some(_) => words.push((slot(prepared, from), target)),
                                        None => owned.push((slot(prepared, from), target)),
                                    }
                                }
                                let call = calls.len() as u32;
                                calls.push(Call {
                                    function: id,
                                    arguments: words.into_boxed_slice(),
                                    values: owned.into_boxed_slice(),
                                    destination,
                                    cost: Cost::preflight(
                                        args.len(),
                                        frame_bytes(&callee.function).ok()?,
                                    ),
                                });
                                Action::Call(call)
                            }
                            CallTarget::Print(print) if !matches!(print, Print::Text) => {
                                let [reg] = args.as_slice() else {
                                    return None;
                                };
                                let kind = ScalarKind::of(&function.kinds[reg.0])?;
                                Action::Print(print, kind, slot(prepared, *reg))
                            }
                            _ => return None,
                        }
                    }
                    Op::VecNew { dest, capacity } => schedule(
                        &mut aggregates,
                        AggregateOp::VecNew {
                            dest: slot(prepared, *dest),
                            capacity: slot(prepared, *capacity),
                            maximum: function.kinds[dest.0].sequence_capacity().ok()?,
                        },
                    )?,
                    Op::VecPush {
                        dest,
                        source,
                        value,
                    } => schedule(
                        &mut aggregates,
                        AggregateOp::VecPush {
                            dest: slot(prepared, *dest),
                            source: slot(prepared, *source),
                            value: slot(prepared, *value),
                            maximum: function.kinds[source.0].sequence_capacity().ok()?,
                            moved: prepared
                                .vectors
                                .as_ref()
                                .is_some_and(|plan| plan.moves_push_source(block_id, index)),
                        },
                    )?,
                    Op::Clone { dest, source } if ScalarKind::of(&function.kinds[source.0]).is_none() => {
                        schedule(
                            &mut aggregates,
                            AggregateOp::Clone {
                                dest: slot(prepared, *dest),
                                source: slot(prepared, *source),
                                moved: prepared.vectors.as_ref().is_some_and(|plan|
                                    plan.moves_update_source(block_id, index)),
                            },
                        )?
                    }
                    Op::Index {
                        dest,
                        source,
                        index: position,
                    } => {
                        // Map generators read ordered-map state; they stay on MIR.
                        if !matches!(
                            function.kinds[source.0],
                            ValueShape::Vector(_) | ValueShape::Array(..) | ValueShape::Slice(_)
                        ) {
                            return None;
                        }
                        let target = slot(prepared, *dest);
                        let origin = slot(prepared, *source);
                        let probe = slot(prepared, *position);
                        if matches!(layouts[usize::from(origin)], Layout::Vector(_))
                            && kinds[usize::from(probe)] == Some(ScalarKind::U64)
                        {
                            push_instruction(
                                &mut instructions,
                                &mut spans,
                                &mut start,
                                Instruction { op: Math::IndexRecord, dest: target, left: origin, right: probe },
                            );
                            continue;
                        }
                        // An in-span element read needs a `u64` index (so the
                        // negative-index diagnostic stays on the slow path) and
                        // an element shape equal to the destination's kind.
                        let inline = match ScalarKind::of(&function.kinds[dest.0]) {
                            Some(kind)
                                if kinds[usize::from(target)] == Some(kind)
                                    && kinds[usize::from(origin)].is_none()
                                    && kinds[usize::from(probe)] == Some(ScalarKind::U64) =>
                            {
                                element_shape(&function.kinds[source.0])
                                    .and_then(ScalarKind::of)
                                    .filter(|element| *element == kind)
                                    .map(|_| kind)
                            }
                            _ => None,
                        };
                        if let Some(kind) = inline {
                            push_instruction(
                                &mut instructions,
                                &mut spans,
                                &mut start,
                                Instruction {
                                    op: Math::IndexSeq(kind),
                                    dest: target,
                                    left: origin,
                                    right: probe,
                                },
                            );
                            continue;
                        }
                        schedule(
                            &mut aggregates,
                            AggregateOp::Index {
                                dest: target,
                                source: origin,
                                index: probe,
                            },
                        )?
                    }
                    Op::Len { dest, source } => {
                        if !matches!(
                            function.kinds[source.0],
                            ValueShape::Vector(_) | ValueShape::Array(..) | ValueShape::Slice(_)
                        ) {
                            return None;
                        }
                        let target = slot(prepared, *dest);
                        let origin = slot(prepared, *source);
                        // A length is total for the sequence shapes admitted
                        // above, so it never needs to leave the span.
                        if kinds[usize::from(target)] == Some(ScalarKind::U64)
                            && kinds[usize::from(origin)].is_none()
                        {
                            push_instruction(
                                &mut instructions,
                                &mut spans,
                                &mut start,
                                Instruction {
                                    op: Math::Length,
                                    dest: target,
                                    left: origin,
                                    right: 0,
                                },
                            );
                            continue;
                        }
                        schedule(
                            &mut aggregates,
                            AggregateOp::Len {
                                dest: target,
                                source: origin,
                            },
                        )?
                    }
                    Op::Record {
                        dest,
                        fields: operands,
                    } => {
                        let first = u32::try_from(fields.len()).ok()?;
                        let count = u16::try_from(operands.len()).ok()?;
                        fields.extend(operands.iter().map(|&reg| slot(prepared, reg)));
                        let target = slot(prepared, *dest);
                        if let (Layout::Record(_), Ok(first)) = (layouts[usize::from(target)], u16::try_from(first)) {
                            push_instruction(
                                &mut instructions,
                                &mut spans,
                                &mut start,
                                Instruction { op: Math::PackRecord, dest: target, left: first, right: count },
                            );
                            continue;
                        }
                        schedule(
                            &mut aggregates,
                            AggregateOp::Record {
                                dest: target,
                                first,
                                count,
                            },
                        )?
                    }
                    Op::Field { dest, source, index } => {
                        let target = slot(prepared, *dest);
                        let origin = slot(prepared, *source);
                        // A field read stays in the span when the struct's
                        // static field shape is exactly the destination's
                        // scalar kind: then the bit layout cannot mismatch and
                        // the read is total over verified values.
                        let narrow = u16::try_from(*index).ok();
                        let inline = narrow
                            .filter(|_| kinds[usize::from(origin)].is_none())
                            .and_then(|index| {
                                let kind = ScalarKind::of(&function.kinds[dest.0])?;
                                if kinds[usize::from(target)] != Some(kind) {
                                    return None;
                                }
                                let field =
                                    struct_field(&function.kinds[source.0], usize::from(index))?;
                                (ScalarKind::of(field) == Some(kind)).then_some((kind, index))
                            });
                        if let Some((kind, index)) = inline {
                            push_instruction(
                                &mut instructions,
                                &mut spans,
                                &mut start,
                                Instruction {
                                    op: if matches!(layouts[usize::from(origin)], Layout::Record(_)) {
                                        Math::RecordWord
                                    } else {
                                        Math::Field(kind)
                                    },
                                    dest: target,
                                    left: origin,
                                    right: index,
                                },
                            );
                            continue;
                        }
                        schedule(
                            &mut aggregates,
                            AggregateOp::Field {
                                dest: target,
                                source: origin,
                                index: narrow?,
                            },
                        )?
                    }
                    Op::WithField {
                        dest,
                        source,
                        index,
                        value,
                    } => schedule(
                        &mut aggregates,
                        AggregateOp::WithField {
                            dest: slot(prepared, *dest),
                            source: slot(prepared, *source),
                            index: u16::try_from(*index).ok()?,
                            value: slot(prepared, *value),
                        },
                    )?,
                    Op::Make {
                        dest,
                        variant,
                        payload,
                    } => schedule(
                        &mut aggregates,
                        AggregateOp::Make {
                            dest: slot(prepared, *dest),
                            variant: *variant,
                            payload: payload.map(|reg| slot(prepared, reg)),
                        },
                    )?,
                    Op::Test {
                        dest,
                        source,
                        variant,
                    } => {
                        let target = slot(prepared, *dest);
                        let origin = slot(prepared, *source);
                        // Every variant tag fits one word, and a non-variant
                        // operand simply fails the test, so this is total too.
                        let code = variant_code(*variant).filter(|_| {
                            kinds[usize::from(target)] == Some(ScalarKind::Bool)
                                && kinds[usize::from(origin)].is_none()
                        });
                        if let Some(code) = code {
                            push_instruction(
                                &mut instructions,
                                &mut spans,
                                &mut start,
                                Instruction {
                                    op: Math::IsVariant,
                                    dest: target,
                                    left: origin,
                                    right: code,
                                },
                            );
                            continue;
                        }
                        schedule(
                            &mut aggregates,
                            AggregateOp::Test {
                                dest: target,
                                source: origin,
                                variant: *variant,
                            },
                        )?
                    }
                    Op::Extract {
                        dest,
                        source,
                        variant,
                    } => {
                        let target = slot(prepared, *dest);
                        let origin = slot(prepared, *source);
                        // Same proof as a field read, plus the payload shape of
                        // the matched variant. A wrong variant stays a fault.
                        let inline = match ScalarKind::of(&function.kinds[dest.0]) {
                            Some(kind)
                                if kinds[usize::from(target)] == Some(kind)
                                    && kinds[usize::from(origin)].is_none() =>
                            {
                                variant_code(*variant).and_then(|code| {
                                    payload_shape(&function.kinds[source.0], *variant)
                                        .and_then(ScalarKind::of)
                                        .filter(|payload| *payload == kind)
                                        .map(|_| (kind, code))
                                })
                            }
                            _ => None,
                        };
                        if let Some((kind, code)) = inline {
                            push_instruction(
                                &mut instructions,
                                &mut spans,
                                &mut start,
                                Instruction {
                                    op: Math::ExtractSum(kind),
                                    dest: target,
                                    left: origin,
                                    right: code,
                                },
                            );
                            continue;
                        }
                        schedule(
                            &mut aggregates,
                            AggregateOp::Extract {
                                dest: target,
                                source: origin,
                                variant: *variant,
                            },
                        )?
                    }
                    _ => {
                        let scalar = ScalarOp::from_mir(op, function, registers)?;
                        push_instruction(
                            &mut instructions,
                            &mut spans,
                            &mut start,
                            Instruction::encode(scalar, &mut constants)?,
                        );
                        continue;
                    }
                };
                spans.push(Span::new(start, &instructions, action));
                start = instructions.len();
            }
            let mut edge = |target: usize| {
                let entry = if matches!(
                    function.blocks[target].operations.first(),
                    Some(Op::Phi { .. })
                ) {
                    let mut copies: Vec<(u16, u16)> = Vec::new();
                    let mut owned: Vec<(u16, u16, Transfer)> = Vec::new();
                    let mut stages = false;
                    let cost = match prepared.flow.scalar_phi(target, block_id) {
                        Some(plan) => {
                            copies.extend(
                                plan.assignments
                                    .iter()
                                    .map(|&(a, b)| (a.0 as u16, b.0 as u16)),
                            );
                            stages = plan.stages;
                            Cost { fuel: plan.fuel, scratch: plan.scratch }
                        }
                        None => {
                            // Mixed or owned edge: the ownership plan carries
                            // the exact move/copy decision for every operand.
                            let plan =
                                prepared.vectors.as_ref()?.phi_edge(target, block_id)?;
                            for phi in &plan.assignments {
                                let (from, to) =
                                    (slot(prepared, phi.source), slot(prepared, phi.dest));
                                if ScalarKind::of(&function.kinds[phi.dest.0]).is_some() {
                                    if from != to {
                                        copies.push((from, to));
                                    }
                                } else if from != to {
                                    owned.push((from, to, phi.transfer));
                                }
                            }
                            let count = plan.assignments.len();
                            Cost {
                                fuel: 4 * count as u64 + 1,
                                scratch: 4 * count * VALUE_BYTES + count * super::VECTOR_PHI_SLOT_BYTES,
                            }
                        }
                    };
                    let stages = stages
                        || copies
                            .iter()
                            .any(|&(from, _)| copies.iter().any(|&(_, to)| to == from));
                    if stages && copies.len() > STAGED_SLOTS {
                        return None;
                    }
                    let owned_stages = owned
                        .iter()
                        .any(|&(from, _, _)| owned.iter().any(|&(_, to, _)| to == from));
                    let id = entries.len() as u32;
                    let entry = if owned.is_empty() { id } else { id | OWNED_ENTRY };
                    entries.push(Entry {
                        cost: Cost { fuel: cost.fuel - 1, scratch: cost.scratch },
                        copies: copies.into_boxed_slice(),
                        owned: owned.into_boxed_slice(),
                        stages,
                        owned_stages,
                    });
                    entry
                } else {
                    SIMPLE_ENTRY
                };
                Some(Edge {
                    span: target as u32,
                    entry,
                })
            };
            let action = match *block.exit.as_ref()? {
                Exit::Jump(target) => Action::Jump(edge(target.0)?),
                Exit::Branch { condition, yes, no } => {
                    Action::Branch(slot(prepared, condition), [edge(no.0)?, edge(yes.0)?])
                }
                Exit::Return(reg) => Action::Return(Some(slot(prepared, reg))),
                Exit::ReturnUnit => Action::Return(None),
                Exit::Trap => Action::Trap,
                Exit::ReturnCaptured { .. } => return None,
            };
            spans.push(Span::new(start, &instructions, action));
        }
        for &start in &block_starts {
            let span = &mut spans[start as usize];
            span.cost.fuel += 1;
            span.steps += 1;
        }
        let span_cost = spans.iter().fold(Cost::default(), |largest, span| Cost {
            fuel: largest.fuel.max(span.cost.fuel),
            scratch: largest.scratch.max(span.cost.scratch),
        });
        // A block's base cost is encoded in its first span. An incoming Phi
        // can add copies and scratch, independently of which span is taken.
        let phi_cost = entries.iter().fold(Cost::default(), |largest, entry| Cost {
            fuel: largest.fuel.max(entry.cost.fuel),
            scratch: largest.scratch.max(entry.cost.scratch),
        });
        let mut batch_cost = span_cost.then(phi_cost);
        let max_span_fuel = batch_cost.fuel.max(1);
        batch_cost.fuel = max_span_fuel.saturating_mul(SPANS_PER_CHECK as u64);
        let wide_batch_fuel = max_span_fuel.saturating_mul(WIDE_SPANS_PER_CHECK as u64);
        for span in &mut spans {
            let resolve = |edge: &mut Edge| edge.span = block_starts[edge.span as usize];
            match &mut span.action {
                Action::Jump(edge) => resolve(edge),
                Action::Branch(_, edges) => edges.iter_mut().for_each(resolve),
                _ => {}
            }
        }
        Some(Self {
            instructions: instructions.into_boxed_slice(),
            constants: constants.into_boxed_slice(),
            spans: spans.into_boxed_slice(),
            entries: entries.into_boxed_slice(),
            batch_cost,
            wide_batch_fuel,
            calls: calls.into_boxed_slice(),
            aggregates: aggregates.into_boxed_slice(),
            fields: fields.into_boxed_slice(),
            parameters: function
                .parameters
                .iter()
                .map(|&reg| (slot(prepared, reg), ScalarKind::of(&function.kinds[reg.0])))
                .collect(),
            kinds: kinds.into_boxed_slice(),
            shapes: shapes.into_boxed_slice(),
            layouts: layouts.into_boxed_slice(),
            reply: match function.signature.result.as_ref() {
                None => Reply::Unit,
                Some(shape) => match ScalarKind::of(shape) {
                    Some(kind) => Reply::Scalar(kind),
                    None => Reply::Owned,
                },
            },
            register_count: function.kinds.len(),
            owns_values: function
                .kinds
                .iter()
                .any(|shape| ScalarKind::of(shape).is_none()),
            bytes: frame_bytes(function).ok()?,
        })
    }
}

pub(super) fn prepare(functions: &[PreparedFunction]) -> Vec<Option<Code>> {
    let mut plans: Vec<_> = functions
        .iter()
        .map(|f| Code::compile(f, functions))
        .collect();
    let mut callers = vec![Vec::new(); plans.len()];
    let mut unsupported = VecDeque::new();
    for (index, plan) in plans.iter().enumerate() {
        if let Some(plan) = plan {
            for call in &plan.calls {
                callers[call.function].push(index);
            }
        } else {
            unsupported.push_back(index);
        }
    }
    // A callee outside the supported subset keeps its whole reachable caller
    // on MIR. Selection completes before any user code or output runs.
    while let Some(index) = unsupported.pop_front() {
        for &caller in &callers[index] {
            if plans[caller].take().is_some() {
                unsupported.push_back(caller);
            }
        }
    }
    plans
}

trait Registers: Default {
    type Window;
    fn allocate(&mut self, count: usize) -> Result<Self::Window, Error>;
    fn words<'a>(&'a mut self, window: &'a mut Self::Window) -> &'a mut [u64];
    fn arguments(&mut self, from: &Self::Window, to: &mut Self::Window, moves: &[(u16, u16)]);
    fn release(&mut self, window: Self::Window);
}

#[derive(Default)]
struct Separate(Vec<u64>);

impl Registers for Separate {
    type Window = Vec<u64>;
    fn allocate(&mut self, count: usize) -> Result<Self::Window, Error> {
        let mut window = std::mem::take(&mut self.0);
        window
            .try_reserve(count)
            .map_err(|_| Error::MemoryExceeded)?;
        window.resize(count, 0);
        Ok(window)
    }
    fn words<'a>(&'a mut self, window: &'a mut Self::Window) -> &'a mut [u64] {
        window
    }
    fn arguments(&mut self, from: &Self::Window, to: &mut Self::Window, moves: &[(u16, u16)]) {
        for &(source, dest) in moves {
            to[usize::from(dest)] = from[usize::from(source)];
        }
    }
    fn release(&mut self, mut window: Self::Window) {
        window.clear();
        self.0 = window;
    }
}

#[derive(Default)]
struct Contiguous {
    words: Vec<u64>,
    top: usize,
}

impl Registers for Contiguous {
    type Window = std::ops::Range<usize>;
    fn allocate(&mut self, count: usize) -> Result<Self::Window, Error> {
        let start = self.top;
        let end = add(start, count)?;
        if end > self.words.len() {
            self.words
                .try_reserve(end - self.words.len())
                .map_err(|_| Error::MemoryExceeded)?;
            self.words.resize(end, 0);
        }
        self.top = end;
        Ok(start..end)
    }
    fn words<'a>(&'a mut self, window: &'a mut Self::Window) -> &'a mut [u64] {
        &mut self.words[window.clone()]
    }
    fn arguments(&mut self, from: &Self::Window, to: &mut Self::Window, moves: &[(u16, u16)]) {
        for &(source, dest) in moves {
            self.words[to.start + usize::from(dest)] = self.words[from.start + usize::from(source)];
        }
    }
    fn release(&mut self, window: Self::Window) {
        // Every reuse defines parameters up front. The verifier proves all
        // other reads have an intervening SSA definition in this invocation.
        self.top = window.start;
    }
}

struct CallFrame<'a, Window> {
    code: &'a Code,
    next: Edge,
    window: Window,
    return_to: Option<(u16, bool)>,
    /// This frame's slice of the executor's value register arena.
    values: std::ops::Range<usize>,
    /// Word window plus every owned byte the frame currently holds. Released
    /// as a single figure when the frame returns.
    bytes: usize,
}

struct Executor<'a, R: Registers> {
    code: &'a [Option<Code>],
    options: Options,
    remaining: u64,
    next_control_check: u64,
    live: usize,
    output: Vec<u8>,
    stats: Stats,
    regs: R,
    frames: Vec<CallFrame<'a, R::Window>>,
    /// Owned registers of every live frame, laid out as a stack.
    values: Vec<SlotState>,
    /// One bounded, invocation-local buffer for recycled record batches.
    spare_rows: Vec<Row>,
    /// Arguments that must be cloned into the callee's value file.
    pending: Vec<(u16, SlotState)>,
}

struct SpanBudget {
    remaining: u64,
    steps: u64,
    scratch: usize,
    room: usize,
}

impl SpanBudget {
    #[inline(always)]
    fn run<const BATCH: bool>(
        &mut self,
        code: &Code,
        next: &mut Edge,
        slots: &mut [u64],
        values: &mut [SlotState],
        limit: usize,
    ) -> Result<Option<Action>, Error> {
        let count = if BATCH { limit } else { 1 };
        if BATCH {
            self.scratch = code.batch_cost.scratch;
        }
        let mut remaining = self.remaining;
        let mut steps = self.steps;
        let mut edge = *next;
        let spans = &*code.spans;
        let entries = &*code.entries;
        let all_instructions = &*code.instructions;
        for _ in 0..count {
            let span = &spans[edge.span as usize];
            if BATCH {
                let mut fuel = span.cost.fuel;
                if edge.entry != SIMPLE_ENTRY {
                    let phi = &entries[(edge.entry & !OWNED_ENTRY) as usize];
                    fuel += phi.cost.fuel;
                    phi.apply(slots);
                }
                // Record the span's estimated work even if an instruction traps.
                remaining -= fuel;
                steps += u64::from(span.steps);
            } else {
                let phi = if edge.entry != SIMPLE_ENTRY {
                    Some(&entries[(edge.entry & !OWNED_ENTRY) as usize])
                } else {
                    None
                };
                let mut cost = span.cost;
                if let Some(phi) = phi {
                    cost = cost.then(phi.cost);
                }
                if cost.scratch > self.room {
                    self.remaining = remaining;
                    self.steps = steps;
                    *next = edge;
                    return Err(Error::MemoryExceeded);
                }
                self.scratch = self.scratch.max(cost.scratch);
                remaining -= cost.fuel;
                steps += u64::from(span.steps);
                if let Some(phi) = phi {
                    phi.apply(slots);
                }
            }
            let start = span.start as usize;
            let instructions = &all_instructions[start..start + usize::from(span.count)];
            for op in instructions {
                if let Err(err) = op.execute(slots, code, values) {
                    self.remaining = remaining;
                    self.steps = steps;
                    *next = edge;
                    return Err(err.error());
                }
            }
            edge = match span.action {
                Action::Continue => Edge {
                    span: edge.span + 1,
                    entry: SIMPLE_ENTRY,
                },
                Action::Jump(target) => target,
                Action::Branch(reg, ref edges) => {
                    if slots[usize::from(reg)] == 0 {
                        edges[0]
                    } else {
                        edges[1]
                    }
                }
                action => {
                    self.remaining = remaining;
                    self.steps = steps;
                    *next = edge;
                    return Ok(Some(action));
                }
            };
            // Owned Phi operands need the outer executor to move values.
            if edge.entry & OWNED_ENTRY != 0 {
                self.remaining = remaining;
                self.steps = steps;
                *next = edge;
                return Ok(Some(Action::Reenter));
            }
        }
        self.remaining = remaining;
        self.steps = steps;
        *next = edge;
        Ok(None)
    }
}

pub(super) fn run(
    all: &[Option<Code>],
    code: &Code,
    values: &[Value],
    options: Options,
    engine: Engine,
) -> Outcome {
    match engine {
        Engine::Bytecode => Executor::<Separate>::run(all, code, values, options),
        Engine::BytecodeStack | Engine::Tiered => {
            Executor::<Contiguous>::run(all, code, values, options)
        }
        Engine::Mir | Engine::CraneliftJit => unreachable!("dedicated backend dispatched by Program"),
    }
}

impl<'a, R: Registers> Executor<'a, R> {
    fn run(all: &'a [Option<Code>], code: &'a Code, values: &[Value], options: Options) -> Outcome {
        let mut vm = Self {
            code: all,
            remaining: u64::MAX,
            next_control_check: CONTROL_STEP_INTERVAL,
            options,
            live: 0,
            output: Vec::new(),
            stats: Stats::default(),
            regs: R::default(),
            frames: Vec::new(),
            values: Vec::new(),
            spare_rows: Vec::new(),
            pending: Vec::new(),
        };
        let (reply, error) = match vm.execute(code, values) {
            Ok(reply) => (reply, None),
            Err(error) => (None, Some(error)),
        };
        Outcome {
            reply,
            error,
            output: vm.output,
            stats: vm.stats,
        }
    }

    fn base(&self) -> usize {
        // Increasing either term goes through a checked memory reservation.
        self.live + self.output.len()
    }

    fn reserve_memory(&mut self, needed: usize) -> Result<(), Error> {
        let room = self.options.max_memory_bytes.checked_sub(needed)
            .ok_or(Error::MemoryExceeded)?;
        if self.spare_rows.capacity() * ROW_BYTES > room {
            self.spare_rows = Vec::new();
        }
        let peak = needed + self.spare_rows.capacity() * ROW_BYTES;
        self.stats.peak_memory_bytes = self.stats.peak_memory_bytes.max(peak);
        Ok(())
    }

    fn recycle_rows(&mut self, value: Option<Stored>) {
        if let Some(Stored::Records(mut buffer)) = value {
            let capacity = buffer.rows.capacity();
            if capacity > self.spare_rows.capacity() && capacity <= MAX_CACHED_ROWS
                && capacity * ROW_BYTES <= self.options.max_memory_bytes - self.base()
            {
                buffer.rows.clear();
                self.spare_rows = buffer.rows;
            }
        }
    }

    fn spend(&mut self, cost: Cost, steps: u64) -> Result<(), Error> {
        self.stats.fuel_used = self.stats.fuel_used.saturating_add(cost.fuel);
        self.reserve_memory(add(self.base(), cost.scratch)?)?;
        self.stats.steps += steps;
        Ok(())
    }

    fn push(
        &mut self,
        code: &'a Code,
        window: R::Window,
        return_to: Option<(u16, bool)>,
    ) -> Result<(), Error> {
        // The entry or call already reserved this storage as scratch.
        self.live = add(self.live, code.bytes)?;
        let start = self.values.len();
        let end = if code.owns_values {
            let end = add(start, code.register_count)?;
            self.values.resize_with(end, SlotState::default);
            end
        } else {
            start
        };
        self.frames.push(CallFrame {
            code,
            next: Edge {
                span: 0,
                entry: SIMPLE_ENTRY,
            },
            window,
            return_to,
            values: start..end,
            bytes: code.bytes,
        });
        self.stats.max_depth = self.stats.max_depth.max(self.frames.len());
        Ok(())
    }

    fn slot_word(&mut self, slot: u16) -> u64 {
        let frame = self.frames.last_mut().unwrap();
        self.regs.words(&mut frame.window)[usize::from(slot)]
    }

    fn code_kind(&self, slot: u16) -> Option<ScalarKind> {
        self.frames.last().unwrap().code.kinds[usize::from(slot)]
    }

    fn code_shape(&self, slot: u16) -> Option<&ValueShape> {
        self.frames
            .last()
            .unwrap()
            .code
            .shapes
            .get(usize::from(slot))
            .and_then(Option::as_ref)
    }

    fn layout(&self, slot: u16) -> Layout {
        self.frames.last().unwrap().code.layouts[usize::from(slot)]
    }

    fn owned_index(&self, slot: u16) -> usize {
        self.frames.last().unwrap().values.start + usize::from(slot)
    }

    fn copy_state(&mut self, index: usize) -> Result<SlotState, Error> {
        let state = &self.values[index];
        let Some(Stored::Records(buffer)) = &state.value else {
            let bytes = state.bytes;
            if bytes > 0 {
                self.reserve_memory(add(self.base(), bytes)?)?;
            }
            return Ok(self.values[index].clone());
        };
        let length = buffer.rows.len();
        let capacity = buffer.capacity;
        self.reserve_memory(add(self.base(), length * ROW_BYTES)?)?;
        let mut rows = Vec::new();
        rows.try_reserve_exact(length).map_err(|_| Error::MemoryExceeded)?;
        let Some(Stored::Records(buffer)) = &self.values[index].value else {
            unreachable!("checked record vector");
        };
        for chunk in buffer.rows.chunks(MAX_CACHED_ROWS) {
            if length > MAX_CACHED_ROWS {
                self.options.check_control()?;
            }
            rows.extend_from_slice(chunk);
        }
        let buffer = RecordBuffer { rows, capacity };
        Ok(SlotState { bytes: buffer.bytes()?, value: Some(Stored::Records(buffer)) })
    }

    /// Read one operand, materialising a scalar word into a value only when
    /// the static slot kind says this register is scalar.
    fn operand(&mut self, slot: u16) -> Result<Value, Error> {
        match self.code_kind(slot) {
            Some(kind) => {
                let word = self.slot_word(slot);
                Ok(kind.value(word))
            }
            None => {
                let index = self.owned_index(slot);
                let layout = self.layout(slot);
                let value = self.values[index].value.as_ref()
                    .ok_or_else(|| Error::InvalidPlan("owned register unavailable".into()))?;
                let scratch = value.materialized_bytes(layout)?;
                if scratch > 0 {
                    self.reserve_memory(add(self.base(), scratch)?)?;
                }
                self.values[index].value.as_ref().expect("checked register")
                    .to_value(layout, &self.options)
            }
        }
    }

    /// Inspect an operand in place. Aggregates are borrowed rather than
    /// cloned, which keeps field reads and variant tests off the allocator.
    fn peek<T>(
        &mut self,
        slot: u16,
        inspect: impl FnOnce(&Value) -> Result<T, Error>,
    ) -> Result<T, Error> {
        match self.code_kind(slot) {
            Some(kind) => {
                let word = self.slot_word(slot);
                inspect(&kind.value(word))
            }
            None => {
                let base = self.frames.last().unwrap().values.start;
                match self.values[base + usize::from(slot)].value.as_ref() {
                    Some(Stored::Value(value)) => inspect(value),
                    Some(_) => inspect(&self.operand(slot)?),
                    None => Err(Error::InvalidPlan("owned register unavailable".into())),
                }
            }
        }
    }

    /// Read a sequence position or allocation size operand.
    fn as_index(&mut self, slot: u16) -> Result<usize, Error> {
        match self.operand(slot)? {
            Value::U64(number) => usize::try_from(number)
                .map_err(|_| Error::InvalidValue("index exceeds address space".into())),
            Value::I64(number) => usize::try_from(number)
                .map_err(|_| Error::InvalidValue("sequence index must be nonnegative".into())),
            _ => Err(Error::InvalidPlan("index operand must be an integer".into())),
        }
    }

    /// Detach an owned register. Its bytes stay charged until the caller
    /// installs the value in a new slot or releases its frame.
    fn take_owned(&mut self, slot: u16) -> SlotState {
        let index = self.owned_index(slot);
        std::mem::take(&mut self.values[index])
    }

    /// Commit an operand back into a register, moving an owned value instead
    /// of copying it.
    fn commit(&mut self, slot: u16, value: Value) -> Result<(), Error> {
        match self.code_kind(slot) {
            Some(kind) => {
                let word = kind
                    .bits(&value)
                    .ok_or_else(|| Error::InvalidValue("scalar slot received a value".into()))?;
                let frame = self.frames.last_mut().unwrap();
                self.regs.words(&mut frame.window)[usize::from(slot)] = word;
                Ok(())
            }
            None => {
                let layout = self.layout(slot);
                if let (Layout::Vector(_), Value::Vector { elements, capacity }) = (layout, &value) {
                    let bytes = elements.len().max(*capacity).checked_mul(ROW_BYTES)
                        .ok_or(Error::MemoryExceeded)?;
                    self.reserve_memory(add(self.base(), bytes)?)?;
                }
                let value = Stored::from_value(value, layout, &self.options)?;
                self.commit_stored(slot, value, 0)
            }
        }
    }

    fn commit_stored(&mut self, slot: u16, value: Stored, released: usize) -> Result<(), Error> {
        let bytes = match &value {
            Stored::Value(value) => {
                let shape = self.code_shape(slot)
                    .ok_or_else(|| Error::InvalidPlan("unknown owned slot".into()))?;
                super::typed_logical_bytes(value, shape).map_err(Error::Runtime)?
            }
            Stored::Record(_) => 0,
            Stored::Records(buffer) => buffer.bytes()?,
        };
        let index = self.owned_index(slot);
        self.store_state(index, SlotState { value: Some(value), bytes }, released)
    }

    fn store_state(&mut self, index: usize, state: SlotState, released: usize) -> Result<(), Error> {
        let claimed = state.bytes;
        let previous = std::mem::replace(&mut self.values[index], state);
        self.settle(released + previous.bytes, claimed)?;
        self.recycle_rows(previous.value);
        Ok(())
    }

    /// Merge owned registers on a block entry. The ownership plan already
    /// decided, per operand, whether the predecessor still needs the value:
    /// a dead operand is taken, a live one is copied.
    fn apply_owned(&mut self, entry: &Entry) -> Result<(), Error> {
        let base = self.frames.last().unwrap().values.start;
        if entry.owned_stages {
            let mut staged = Vec::with_capacity(entry.owned.len());
            let mut staged_copies = 0;
            for &(from, to, transfer) in entry.owned.iter() {
                let index = base + usize::from(from);
                let (state, released) = match transfer {
                    Transfer::Move => {
                        let state = std::mem::take(&mut self.values[index]);
                        let bytes = state.bytes;
                        (state, bytes)
                    }
                    Transfer::Copy => {
                        staged_copies = add(staged_copies, self.values[index].bytes)?;
                        self.reserve_memory(add(self.base(), staged_copies)?)?;
                        (self.copy_state(index)?, 0)
                    }
                };
                staged.push((to, state, released));
            }
            for (to, state, released) in staged {
                self.store_state(base + usize::from(to), state, released)?;
            }
            return Ok(());
        }
        for &(from, to, transfer) in entry.owned.iter() {
            let target = base + usize::from(to);
            let (state, released) = match transfer {
                Transfer::Move => {
                    let moved = std::mem::take(&mut self.values[base + usize::from(from)]);
                    let bytes = moved.bytes;
                    (moved, bytes)
                }
                Transfer::Copy => (self.copy_state(base + usize::from(from))?, 0),
            };
            self.store_state(target, state, released)?;
        }
        Ok(())
    }

    /// Move one owned byte count in and one out, then re-check the ceiling.
    fn settle(&mut self, released: usize, claimed: usize) -> Result<(), Error> {
        let live = add(self.live - released, claimed)?;
        self.reserve_memory(add(live, self.output.len())?)?;
        self.live = live;
        if let Some(frame) = self.frames.last_mut() {
            frame.bytes = frame.bytes + claimed - released;
        }
        Ok(())
    }

    fn aggregate(&mut self, op: AggregateOp) -> Result<(), Error> {
        let cost = match op {
            AggregateOp::Record { count, .. } => Cost::preflight(
                usize::from(count),
                usize::from(count).saturating_mul(VALUE_BYTES),
            ),
            AggregateOp::Field { .. } | AggregateOp::Test { .. } => Cost::preflight(1, 0),
            AggregateOp::Extract { .. } => Cost::preflight(1, VALUE_BYTES),
            AggregateOp::WithField { .. } => Cost::preflight(2, 0),
            AggregateOp::Make { payload, .. } => {
                Cost::preflight(usize::from(payload.is_some()) + 1, VALUE_BYTES)
            }
            AggregateOp::VecNew { .. } | AggregateOp::Len { .. } | AggregateOp::Clone { .. } => {
                Cost::preflight(1, 0)
            }
            AggregateOp::VecPush { .. } => Cost::preflight(2, 0),
            AggregateOp::Index { .. } => Cost::preflight(2, VALUE_BYTES),
        };
        self.spend(cost, 1)?;
        match op {
            AggregateOp::VecNew { dest, capacity, maximum } => {
                let capacity = self.as_index(capacity)?;
                if capacity > maximum {
                    return Err(Error::InvalidValue("Vec capacity exceeds its allocation quota".into()));
                }
                if matches!(self.layout(dest), Layout::Vector(_)) {
                    let rows = std::mem::take(&mut self.spare_rows);
                    self.commit_stored(dest, Stored::Records(RecordBuffer { rows, capacity }), 0)
                } else {
                    self.commit(dest, Value::Vector { elements: Default::default(), capacity })
                }
            }
            AggregateOp::VecPush {
                dest,
                source,
                value,
                maximum,
                moved,
            } => {
                let (state, released) = if moved {
                    let state = self.take_owned(source);
                    let bytes = state.bytes;
                    (state, bytes)
                } else {
                    (self.copy_state(self.owned_index(source))?, 0)
                };
                match state.value {
                    Some(Stored::Records(mut buffer)) => {
                        let index = self.owned_index(value);
                        let Some(Stored::Record(row)) = self.values[index].value else {
                            return Err(Error::InvalidPlan("append requires a scalar record".into()));
                        };
                        let length = buffer.rows.len();
                        let needed = length + 1;
                        buffer.capacity = grown_capacity(buffer.capacity, needed, maximum)?;
                        if needed > buffer.rows.capacity() {
                            let capacity = grown_capacity(buffer.rows.capacity(), needed, maximum)?;
                            let temporary = if moved { 0 } else { buffer.rows.capacity() };
                            self.reserve_memory(add(self.base(), (capacity + temporary) * ROW_BYTES)?)?;
                            buffer.rows.try_reserve_exact(capacity - length)
                                .map_err(|_| Error::MemoryExceeded)?;
                        }
                        buffer.rows.push(row);
                        self.commit_stored(dest, Stored::Records(buffer), released)
                    }
                    Some(Stored::Value(Value::Vector { mut elements, capacity })) => {
                        let capacity = grown_capacity(capacity, elements.len() + 1, maximum)?;
                        elements.push(self.operand(value)?);
                        self.commit_stored(dest, Stored::Value(Value::Vector { elements, capacity }), released)
                    }
                    _ => Err(Error::InvalidPlan("append requires Vec".into())),
                }
            }
            AggregateOp::Clone { dest, source, moved } => {
                let (state, released) = if moved {
                    let state = self.take_owned(source);
                    let bytes = state.bytes;
                    (state, bytes)
                } else {
                    (self.copy_state(self.owned_index(source))?, 0)
                };
                self.store_state(self.owned_index(dest), state, released)
            }
            AggregateOp::Index {
                dest,
                source,
                index,
            } => {
                let position = self.as_index(index)?;
                if let Some(Stored::Records(buffer)) = &self.values[self.owned_index(source)].value {
                    let row = buffer.rows.get(position).copied().ok_or_else(|| {
                        Error::InvalidValue("sequence index out of bounds".into())
                    })?;
                    return self.commit_stored(dest, Stored::Record(row), 0);
                }
                let selected = self.peek(source, |value| match value {
                    Value::Vector { elements, .. } => elements.get(position).cloned().ok_or_else(|| {
                        Error::InvalidValue("sequence index out of bounds".into())
                    }),
                    Value::Array(elements)
                    | Value::Slice(elements) => elements.get(position).cloned().ok_or_else(|| {
                        Error::InvalidValue("sequence index out of bounds".into())
                    }),
                    _ => Err(Error::InvalidPlan("index requires a sequence".into())),
                })?;
                self.commit(dest, selected)
            }
            AggregateOp::Len { dest, source } => {
                let len = self.peek(source, |value| match value {
                    Value::Vector { elements, .. } => Ok(elements.len()),
                    Value::Array(elements)
                    | Value::Slice(elements) => Ok(elements.len()),
                    _ => Err(Error::InvalidPlan("length requires a sequence".into())),
                })?;
                self.commit(dest, Value::U64(len as u64))
            }
            AggregateOp::Record { dest, first, count } => {
                let count = usize::from(count);
                if matches!(self.layout(dest), Layout::Record(_)) {
                    let mut row = Row::default();
                    for (offset, word) in row[..count].iter_mut().enumerate() {
                        let field = self.frames.last().unwrap().code.fields[first as usize + offset];
                        *word = self.slot_word(field);
                    }
                    return self.commit_stored(dest, Stored::Record(row), 0);
                }
                let mut values = Vec::with_capacity(count);
                for offset in 0..count {
                    let field = self.frames.last().unwrap().code.fields[first as usize + offset];
                    values.push(self.operand(field)?);
                }
                self.commit(dest, Value::Record(values))
            }
            AggregateOp::Field {
                dest,
                source,
                index,
            } => {
                let index = usize::from(index);
                let field = self.peek(source, |value| match value {
                    Value::Record(values) => values.get(index).cloned().ok_or_else(|| {
                        Error::InvalidPlan("struct field index out of bounds".into())
                    }),
                    _ => Err(Error::InvalidPlan("field read requires a struct".into())),
                })?;
                self.commit(dest, field)
            }
            AggregateOp::WithField {
                dest,
                source,
                index,
                value,
            } => {
                let index = usize::from(index);
                if let Some(Stored::Record(mut row)) = self.values[self.owned_index(source)].value {
                    row[index] = self.slot_word(value);
                    return self.commit_stored(dest, Stored::Record(row), 0);
                }
                let mut record = self.operand(source)?;
                let field = self.operand(value)?;
                let Value::Record(values) = &mut record else {
                    return Err(Error::InvalidPlan("field update requires a struct".into()));
                };
                let target = values
                    .get_mut(index)
                    .ok_or_else(|| Error::InvalidPlan("struct field index out of bounds".into()))?;
                *target = field;
                self.commit(dest, record)
            }
            AggregateOp::Make {
                dest,
                variant,
                payload,
            } => {
                let inner = match payload {
                    Some(slot) => Some(Box::new(self.operand(slot)?)),
                    None => None,
                };
                let value = match (variant, inner) {
                    (SumVariant::None, None) => Value::None,
                    (SumVariant::Some, Some(value)) => Value::Some(value),
                    (SumVariant::Ok, Some(value)) => Value::Ok(value),
                    (SumVariant::Err, Some(value)) => Value::Err(value),
                    (SumVariant::Named(tag), payload) => Value::Variant { tag, payload },
                    _ => return Err(Error::InvalidPlan("constructor arity mismatch".into())),
                };
                self.commit(dest, value)
            }
            AggregateOp::Test {
                dest,
                source,
                variant,
            } => {
                let matched = self.peek(source, |value| Ok(variant_of(value) == Some(variant)))?;
                self.commit(dest, Value::Bool(matched))
            }
            AggregateOp::Extract {
                dest,
                source,
                variant,
            } => {
                let payload = self.peek(source, |value| {
                    if variant_of(value) != Some(variant) {
                        return Err(Error::Runtime(Fault::WrongVariant));
                    }
                    match value {
                        Value::Some(inner) | Value::Ok(inner) | Value::Err(inner) => {
                            Ok((**inner).clone())
                        }
                        Value::Variant {
                            payload: Some(inner),
                            ..
                        } => Ok((**inner).clone()),
                        _ => Err(Error::Runtime(Fault::WrongVariant)),
                    }
                })?;
                self.commit(dest, payload)
            }
        }
    }

    fn advance(&mut self, interruptible: bool) -> Result<Action, Error> {
        let start_steps = self.stats.steps;
        let mut next_control_check = self.next_control_check;
        // Owned Phi operands move through the frame's value file, which needs
        // the whole machine, so they are settled before the window borrow.
        let mut next = self.frames.last().unwrap().next;
        if next.entry & OWNED_ENTRY != 0 {
            if interruptible {
                self.options.check_control()?;
            }
            let code: &'a Code = self.frames.last().unwrap().code;
            let entry = &code.entries[(next.entry & !OWNED_ENTRY) as usize];
            let cost = entry.cost.then(code.spans[next.span as usize].cost);
            if cost.scratch > self.options.max_memory_bytes - self.base() {
                return Err(Error::MemoryExceeded);
            }
            self.apply_owned(entry)?;
        }
        let scratch = self.frames.last().unwrap().code.batch_cost.scratch;
        let base = self.base();
        if scratch.saturating_add(self.spare_rows.capacity() * ROW_BYTES)
            > self.options.max_memory_bytes - base
        {
            self.spare_rows = Vec::new();
        }
        let mut base = base + self.spare_rows.capacity() * ROW_BYTES;
        let mut peak_memory = self.stats.peak_memory_bytes;
        let mut budget = SpanBudget {
            remaining: self.remaining,
            steps: 0,
            scratch: 0,
            room: self.options.max_memory_bytes - base,
        };
        let result = 'frames: loop {
            let (code, file) = {
                let frame = self.frames.last().unwrap();
                (frame.code, frame.values.clone())
            };
            let action = {
                let frame = self.frames.last_mut().unwrap();
                let slots = self.regs.words(&mut frame.window);
                let values = &mut self.values[file];
                loop {
                    // These checkpoints include work in earlier frames. A scalar
                    // call does not have to read the clock on entry and on return.
                    if interruptible {
                        let steps = start_steps + budget.steps;
                        if steps >= next_control_check {
                            if let Err(error) = self.options.check_control() {
                                break Err(error);
                            }
                            next_control_check = steps.saturating_add(CONTROL_STEP_INTERVAL);
                        }
                    }
                    let action = if budget.room >= code.batch_cost.scratch && budget.remaining >= code.batch_cost.fuel {
                        let limit = if !interruptible && budget.remaining >= code.wide_batch_fuel {
                            WIDE_SPANS_PER_CHECK
                        } else {
                            SPANS_PER_CHECK
                        };
                        budget.run::<true>(code, &mut next, slots, values, limit)
                    } else {
                        budget.run::<false>(code, &mut next, slots, values, 1)
                    };
                    match action {
                        Ok(Some(action)) => break Ok(action),
                        Err(error) => break Err(error),
                        Ok(None) => {}
                    }
                }
            };
            match action {
                Ok(Action::Call(index)) => {
                    let call = &code.calls[index as usize];
                    let callee = self.code[call.function]
                        .as_ref()
                        .expect("closed bytecode call graph");
                    if call.values.is_empty()
                        && !callee.owns_values
                        && call.cost.fuel <= budget.remaining
                        && call.cost.scratch <= budget.room
                    {
                        if self.frames.len() >= self.options.max_depth {
                            budget.remaining -= call.cost.fuel;
                            budget.steps += 1;
                            peak_memory = peak_memory
                                .max(base + budget.scratch)
                                .max(base + call.cost.scratch);
                            budget.scratch = 0;
                            break 'frames Err(Error::DepthExceeded);
                        }
                        let mut window = match self.regs.allocate(callee.register_count) {
                            Ok(window) => window,
                            Err(error) => break 'frames Err(error),
                        };
                        budget.remaining -= call.cost.fuel;
                        budget.steps += 1;
                        peak_memory = peak_memory
                            .max(base + budget.scratch)
                            .max(base + call.cost.scratch);
                        budget.scratch = 0;
                        let caller = self.frames.last_mut().unwrap();
                        caller.next = Edge {
                            span: next.span + 1,
                            entry: SIMPLE_ENTRY,
                        };
                        self.regs.arguments(&caller.window, &mut window, &call.arguments);
                        self.live += callee.bytes;
                        base += callee.bytes;
                        budget.room = self.options.max_memory_bytes - base;
                        peak_memory = peak_memory.max(base);
                        let vlen = self.values.len();
                        self.frames.push(CallFrame {
                            code: callee,
                            next: Edge {
                                span: 0,
                                entry: SIMPLE_ENTRY,
                            },
                            window,
                            return_to: call.destination,
                            values: vlen..vlen,
                            bytes: callee.bytes,
                        });
                        self.stats.max_depth = self.stats.max_depth.max(self.frames.len());
                        next = Edge {
                            span: 0,
                            entry: SIMPLE_ENTRY,
                        };
                        continue 'frames;
                    }
                    break 'frames Ok(Action::Call(index));
                }
                Ok(Action::Return(source)) => {
                    if self.frames.len() > 1
                        && !code.owns_values
                        && self
                            .frames
                            .last()
                            .unwrap()
                            .return_to
                            .is_none_or(|(_, scalar)| scalar)
                    {
                        let return_cost = Cost::preflight(usize::from(source.is_some()), 0);
                        if return_cost.fuel <= budget.remaining {
                            let word = match source {
                                Some(slot) => {
                                    let frame = self.frames.last_mut().unwrap();
                                    self.regs.words(&mut frame.window)[usize::from(slot)]
                                }
                                None => 0,
                            };
                            budget.remaining -= return_cost.fuel;
                            budget.steps += 1;
                            peak_memory = peak_memory.max(base + budget.scratch);
                            budget.scratch = 0;
                            let frame = self.frames.pop().unwrap();
                            self.live -= frame.bytes;
                            base -= frame.bytes;
                            budget.room = self.options.max_memory_bytes - base;
                            self.regs.release(frame.window);
                            let caller = self.frames.last_mut().expect("caller frame");
                            if let Some((dest_slot, true)) = frame.return_to {
                                self.regs.words(&mut caller.window)[usize::from(dest_slot)] = word;
                            }
                            next = caller.next;
                            continue 'frames;
                        }
                    }
                    break 'frames Ok(Action::Return(source));
                }
                other => break 'frames other,
            }
        };
        self.frames.last_mut().unwrap().next = next;
        self.next_control_check = next_control_check;
        self.stats.fuel_used += self.remaining - budget.remaining;
        self.remaining = budget.remaining;
        self.stats.steps += budget.steps;
        self.stats.peak_memory_bytes = peak_memory.max(base + budget.scratch);
        result
    }

    fn execute(&mut self, code: &'a Code, values: &[Value]) -> Result<Option<Value>, Error> {
        self.options.check_control()?;
        if values.len() != code.parameters.len() {
            return Err(Error::InvalidValue("entry parameter count mismatch".into()));
        }
        if self.options.max_depth == 0 {
            return Err(Error::DepthExceeded);
        }
        for (value, &(slot, kind)) in values.iter().zip(&code.parameters) {
            match kind {
                // Preserve diagnostics for malformed host inputs, including f32
                // payloads offered to an f64 entry.
                Some(kind) if kind.bits(value).is_none() => {
                    parameter_shape(kind)
                        .validate_value(value)
                        .map_err(|error| Error::InvalidValue(error.0))?;
                }
                Some(_) => {}
                None => {
                    let shape = code.shapes[usize::from(slot)]
                        .as_ref()
                        .ok_or_else(|| Error::InvalidPlan("unknown entry parameter".into()))?;
                    shape
                        .validate_value(value)
                        .map_err(|error| Error::InvalidValue(error.0))?;
                }
            }
        }
        self.options.check_control()?;
        self.spend(Cost::preflight(values.len(), code.bytes), 0)?;
        let mut window = self.regs.allocate(code.register_count)?;
        for (value, &(slot, kind)) in values.iter().zip(&code.parameters) {
            if let Some(kind) = kind {
                self.regs.words(&mut window)[usize::from(slot)] =
                    kind.bits(value).expect("validated scalar");
            }
        }
        self.push(code, window, None)?;
        for (value, &(slot, kind)) in values.iter().zip(&code.parameters) {
            if kind.is_none() {
                self.commit(slot, value.clone())?;
            }
        }

        let interruptible = self.options.cancel.is_some() || self.options.deadline.is_some();
        loop {
            let action = self.advance(interruptible)?;
            let frame = self.frames.last().unwrap();
            let code = frame.code;
            let next = frame.next;
            let following = Edge {
                span: next.span + 1,
                entry: SIMPLE_ENTRY,
            };
            match action {
                Action::Call(index) => {
                    let call = &code.calls[index as usize];
                    self.spend(call.cost, 1)?;
                    if self.frames.len() >= self.options.max_depth {
                        return Err(Error::DepthExceeded);
                    }
                    let callee = self.code[call.function]
                        .as_ref()
                        .expect("closed bytecode call graph");
                    // Owned arguments are cloned out of the caller before its
                    // window is left behind, matching MIR's by-value passing.
                    // Scalar calls skip the buffer entirely.
                    let pending = if call.values.is_empty() {
                        None
                    } else {
                        if interruptible {
                            self.options.check_control()?;
                        }
                        let mut pending = std::mem::take(&mut self.pending);
                        pending.clear();
                        let mut pending_bytes = 0;
                        for &(from, to) in &call.values {
                            let index = self.owned_index(from);
                            pending_bytes = add(pending_bytes, self.values[index].bytes)?;
                            self.reserve_memory(add(self.base(), add(callee.bytes, pending_bytes)?)?)?;
                            pending.push((to, self.copy_state(index)?));
                        }
                        Some(pending)
                    };
                    let mut window = self.regs.allocate(callee.register_count)?;
                    let caller = self.frames.last_mut().unwrap();
                    self.regs
                        .arguments(&caller.window, &mut window, &call.arguments);
                    caller.next = following;
                    self.push(callee, window, call.destination)?;
                    if let Some(mut pending) = pending {
                        while let Some((slot, state)) = pending.pop() {
                            self.store_state(self.owned_index(slot), state, 0)?;
                        }
                        self.pending = pending;
                    }
                }
                Action::Aggregate(index) => {
                    if interruptible {
                        self.options.check_control()?;
                    }
                    let op = code.aggregates[index as usize];
                    self.aggregate(op)?;
                    self.frames.last_mut().unwrap().next = following;
                }
                Action::Print(print, kind, reg) => {
                    if interruptible {
                        self.options.check_control()?;
                    }
                    self.spend(Cost::preflight(1, 4 * VALUE_BYTES), 1)?;
                    let word = self.regs.words(&mut self.frames.last_mut().unwrap().window)
                        [usize::from(reg)];
                    let bytes = print_bytes(print, &kind.value(word))?;
                    if add(self.output.len(), bytes.len())? > self.options.max_output_bytes {
                        return Err(Error::OutputExceeded);
                    }
                    self.spend(
                        Cost {
                            fuel: 0,
                            scratch: bytes.len(),
                        },
                        0,
                    )?;
                    self.output
                        .try_reserve_exact(bytes.len())
                        .map_err(|_| Error::MemoryExceeded)?;
                    self.output.extend_from_slice(&bytes);
                    self.frames.last_mut().unwrap().next = following;
                }
                Action::Return(source) => {
                    self.spend(Cost::preflight(usize::from(source.is_some()), 0), 1)?;
                    let kind = source.and_then(|slot| code.kinds[usize::from(slot)]);
                    let word = match (source, kind) {
                        (Some(slot), Some(_)) => self.slot_word(slot),
                        _ => 0,
                    };
                    // An owned result leaves the frame with the value it
                    // returns; everything else in the frame is dropped here.
                    let mut owned = match (source, kind) {
                        (Some(slot), None) => Some(self.take_owned(slot)),
                        _ => None,
                    };
                    let reply = if self.frames.len() == 1 {
                        self.options.check_control()?;
                        Some(match code.reply {
                            Reply::Unit => None,
                            Reply::Scalar(kind) => Some(kind.value(word)),
                            Reply::Owned => {
                                let value = owned.take().and_then(|state| state.value)
                                    .expect("verified owned result");
                                let layout = code.layouts[usize::from(source.expect("return slot"))];
                                self.reserve_memory(add(self.base(), value.materialized_bytes(layout)?)?)?;
                                Some(value.into_value(layout, &self.options)?)
                            }
                        })
                    } else {
                        None
                    };
                    let frame = self.frames.pop().unwrap();
                    self.values.truncate(frame.values.start);
                    self.live -= frame.bytes;
                    self.regs.release(frame.window);
                    if let Some(reply) = reply {
                        return Ok(reply);
                    }
                    // A unit call has no destination, so only the presence of a
                    // caller frame decides whether this return goes to the host.
                    let mut moved = None;
                    if let Some(dest) = frame.return_to {
                        let caller = self.frames.last_mut().expect("caller frame");
                        if dest.1 {
                            // Scalars share one bit layout on both sides of the
                            // call, so the word moves as-is.
                            self.regs.words(&mut caller.window)[usize::from(dest.0)] = word;
                        } else {
                            moved = Some((dest.0, owned.expect("verified owned result")));
                        }
                    }
                    if let Some((slot, state)) = moved {
                        self.store_state(self.owned_index(slot), state, 0)?;
                    }
                }
                Action::Trap => {
                    self.spend(Cost::preflight(0, 0), 1)?;
                    return Err(Error::Runtime(Fault::ExplicitTrap));
                }
                // The pending block entry was published by `advance`; the next
                // call settles it before the first span runs.
                Action::Reenter => {}
                _ => unreachable!("local branches run inside advance"),
            }
        }
    }
}

fn variant_of(value: &Value) -> Option<SumVariant> {
    Some(match value {
        Value::None => SumVariant::None,
        Value::Some(_) => SumVariant::Some,
        Value::Ok(_) => SumVariant::Ok,
        Value::Err(_) => SumVariant::Err,
        Value::Variant { tag, .. } => SumVariant::Named(*tag),
        _ => return None,
    })
}

/// Encode a variant tag as a word, so an inline test is one comparison.
fn variant_code(variant: SumVariant) -> Option<u16> {
    Some(match variant {
        SumVariant::None => 0,
        SumVariant::Some => 1,
        SumVariant::Ok => 2,
        SumVariant::Err => 3,
        SumVariant::Named(tag) => u16::try_from(tag).ok()?.checked_add(4)?,
    })
}

/// Borrow an owned register without cloning it.
fn owned(values: &[SlotState], slot: u16) -> Result<&Value, Step> {
    match stored(values, slot)? {
        Stored::Value(value) => Ok(value),
        _ => Err(Step::Missing),
    }
}

fn stored(values: &[SlotState], slot: u16) -> Result<&Stored, Step> {
    values
        .get(usize::from(slot))
        .and_then(|state| state.value.as_ref())
        .ok_or(Step::Missing)
}

/// The static shape of a struct field, used to prove an inline read is total.
fn struct_field(shape: &ValueShape, index: usize) -> Option<&ValueShape> {
    match shape {
        ValueShape::Struct { fields, .. } => fields.get(index).map(|(_, shape)| shape),
        _ => None,
    }
}

/// The element shape of a sequence, used the same way.
fn element_shape(shape: &ValueShape) -> Option<&ValueShape> {
    match shape {
        ValueShape::Vector(element) | ValueShape::Array(element, _) | ValueShape::Slice(element) => {
            Some(element)
        }
        _ => None,
    }
}

/// The payload shape carried by one variant, for the same proof.
fn payload_shape(shape: &ValueShape, variant: SumVariant) -> Option<&ValueShape> {
    match (shape, variant) {
        (ValueShape::Option(inner), SumVariant::Some) => Some(inner),
        (ValueShape::Result(ok, _), SumVariant::Ok) => Some(ok),
        (ValueShape::Result(_, err), SumVariant::Err) => Some(err),
        (ValueShape::Enum { variants, .. }, SumVariant::Named(tag)) => {
            variants.get(tag as usize)?.1.as_ref()
        }
        _ => None,
    }
}

fn field_of(values: &[SlotState], source: u16, index: usize) -> Result<&Value, Step> {
    match owned(values, source)? {
        Value::Record(fields) => fields.get(index).ok_or(Step::Missing),
        _ => Err(Step::Missing),
    }
}

fn sequence_at(values: &[SlotState], source: u16, index: usize) -> Result<&Value, Step> {
    let elements: &[Value] = match owned(values, source)? {
        Value::Vector { elements, .. } => elements.as_slice(),
        Value::Array(elements) | Value::Slice(elements) => elements.as_slice(),
        _ => return Err(Step::Missing),
    };
    elements.get(index).ok_or(Step::Bounds)
}

fn variant_code_of(values: &[SlotState], source: u16) -> Option<u16> {
    variant_code(variant_of(owned(values, source).ok()?)?)
}

/// Unwrap the payload of an already-tested variant without cloning it.
fn payload_of(values: &[SlotState], source: u16, code: u16) -> Result<&Value, Step> {
    if variant_code_of(values, source) != Some(code) {
        return Err(Step::Variant);
    }
    match owned(values, source)? {
        Value::Some(inner) | Value::Ok(inner) | Value::Err(inner) => Ok(inner),
        Value::Variant {
            payload: Some(inner),
            ..
        } => Ok(inner),
        _ => Err(Step::Variant),
    }
}

fn length_of(values: &[SlotState], source: u16) -> Result<u64, Step> {
    match stored(values, source)? {
        Stored::Records(buffer) => Ok(buffer.rows.len() as u64),
        Stored::Value(Value::Vector { elements, .. }) => Ok(elements.len() as u64),
        Stored::Value(Value::Array(elements) | Value::Slice(elements)) => {
            Ok(elements.len() as u64)
        }
        _ => Err(Step::Missing),
    }
}

fn grown_capacity(capacity: usize, needed: usize, maximum: usize) -> Result<usize, Error> {
    if needed > maximum {
        return Err(Error::InvalidValue("Vec capacity exceeds its allocation quota".into()));
    }
    Ok(if needed <= capacity {
        capacity
    } else {
        capacity.saturating_mul(2).max(4).max(needed).min(maximum)
    })
}

fn parameter_shape(kind: ScalarKind) -> ValueShape {
    use celc_mir::sum_layout::FloatKind;
    match kind {
        ScalarKind::I64 => ValueShape::I64,
        ScalarKind::U64 => ValueShape::U64,
        ScalarKind::Bool => ValueShape::Bool,
        ScalarKind::F32 => ValueShape::Float(FloatKind::F32),
        ScalarKind::F64 => ValueShape::Float(FloatKind::F64),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::eval::Program;
    use std::sync::{atomic::AtomicBool, Arc};

    fn compile(source: &str) -> Program {
        let ast = celc_parser::parse(source).unwrap();
        Program::new(celc_mir::nested::lower(&ast).unwrap()).unwrap()
    }

    /// Compare program behavior across executors. Their accounting is local
    /// to the implementation, especially when a quota stops execution.
    fn agree(program: &Program, entry: &str, args: &[Value], options: Options) -> Outcome {
        assert!(
            program.supports_bytecode(entry),
            "fixture fell back to MIR: {entry}"
        );
        let expected = program.run_with_engine(entry, args, options.clone(), Engine::Mir);
        for engine in [Engine::Bytecode, Engine::BytecodeStack] {
            let actual = program.run_with_engine(entry, args, options.clone(), engine);
            assert_eq!(actual.reply, expected.reply, "{entry} {engine:?}");
            assert_eq!(actual.error, expected.error, "{entry} {engine:?}");
            assert_eq!(actual.output, expected.output, "{entry} {engine:?}");
        }
        expected
    }

    #[test]
    fn bytecode_quota_keeps_only_completed_output() {
        let p = compile(
            r#"
            down(n: u64, acc: u64): u64 ->
                if n == 0 -> begin return acc end end,
                return down(n - 1, acc + n)
            .
            main(): u64 ->
                print_u64(7),
                print_u64(down(10, 0)),
                return down(12, 40)
            .
            "#,
        );
        let complete = agree(&p, "main", &[], Options::default());
        assert_eq!(complete.output, b"755");
        assert!(p.supports_bytecode("main"));
        for engine in [Engine::Bytecode, Engine::BytecodeStack] {
            let actual = p.run_with_engine("main", &[], Options::default(), engine);
            assert_eq!(actual.error, None, "{engine:?}");
            assert_eq!(actual.output, b"755");
            assert!(actual.stats.fuel_used > 0);
        }
    }

    #[test]
    fn loop_arithmetic_matches_mir_and_prints() {
        let p = compile(
            r#"
            mix(total: u64, value: u64): u64 ->
                return (total * 31 + value) % 1000003
            .
            main(): u64 ->
                total: u64 = 0,
                i: u64 = 0,
                while i < 40 {
                    total = mix(total, i * 7 + 3),
                    i += 1
                },
                print_u64(total),
                return total
            .
            "#,
        );
        let outcome = agree(&p, "main", &[], Options::default());
        assert!(outcome.error.is_none());
        assert_eq!(outcome.output, b"100520".to_vec());
    }

    #[test]
    fn float_and_signed_paths_match_mir() {
        let p = compile(
            r#"
            main(): u64 ->
                a: f64 = 0.5,
                i: u64 = 0,
                while i < 32 {
                    a = a * 1.5 + 0.25,
                    i += 1
                },
                n: i64 = -100,
                i = 0,
                while i < 8 {
                    n = n * 3 + 7,
                    i += 1
                },
                if a > 1.0 -> begin return 1 end end,
                return 0
            .
            "#,
        );
        agree(&p, "main", &[], Options::default());
    }

    #[test]
    fn struct_construction_and_field_reads_match_mir() {
        let p = compile(
            r#"
            struct Point { x: u64, y: u64 }
            size(point: Point): u64 -> return point.x + point.y .
            main(): u64 ->
                total: u64 = 0,
                i: u64 = 0,
                while i < 9 {
                    total += size(Point { x: i, y: i * 2 }),
                    i += 1
                },
                return total
            .
            "#,
        );
        let outcome = agree(&p, "main", &[], Options::default());
        assert!(outcome.error.is_none());
        assert_eq!(outcome.reply, Some(Value::U64(108)));
    }

    #[test]
    fn sequence_reads_and_lengths_stay_on_the_fast_engine() {
        let p = compile(
            r#"
            main(): u64 ->
                values: Vec<u64> = vec_new(),
                i: u64 = 0,
                while i < 16 {
                    vec_push(values, i * 3 + 1),
                    i += 1
                },
                total: u64 = 0,
                j: u64 = 0,
                n: u64 = len(values),
                while j < n {
                    total = total * 2 + values[j],
                    j += 1
                },
                return total + n
            .
            "#,
        );
        let outcome = agree(&p, "main", &[], Options::default());
        assert!(outcome.error.is_none(), "{:?}", outcome.error);
    }

    #[test]
    fn out_of_bounds_reads_report_the_same_error_as_mir() {
        let p = compile(
            r#"
            main(): u64 ->
                values: Vec<u64> = vec_new(),
                vec_push(values, 7),
                vec_push(values, 9),
                return values[1] + values[5]
            .
            "#,
        );
        let outcome = agree(&p, "main", &[], Options::default());
        assert!(
            matches!(outcome.error, Some(Error::InvalidValue(_))),
            "{:?}",
            outcome.error
        );
    }

    #[test]
    fn result_construction_and_matching_match_mir() {
        let p = compile(
            r#"
            check(n: u64): Result<u64, u64> ->
                if n % 2 == 0 -> begin return Ok(n * 3) end end,
                return Err(n + 1)
            .
            main(): u64 ->
                total: u64 = 0,
                i: u64 = 0,
                while i < 10 {
                    total += case check(i) of Ok(value) -> value; Err(code) -> code end,
                    i += 1
                },
                return total
            .
            "#,
        );
        let outcome = agree(&p, "main", &[], Options::default());
        assert!(outcome.error.is_none());
        assert!(outcome.reply.is_some());
    }

    #[test]
    fn owned_entry_parameter_reaches_the_fast_engine() {
        let p = compile(
            r#"
            struct Point { x: u64, y: u64 }
            size(point: Point): u64 -> return point.x + point.y .
            main(point: Point): u64 -> return size(point) .
            "#,
        );
        let outcome = agree(
            &p,
            "main",
            &[Value::Record(vec![Value::U64(20), Value::U64(22)])],
            Options::default(),
        );
        assert_eq!(outcome.reply, Some(Value::U64(42)));
    }

    #[test]
    fn owned_phi_loops_run_on_the_fast_engine_and_match_mir() {
        // A loop that carries an owned binding merges it through the same
        // ownership plan the MIR interpreter uses, so the whole call graph
        // stays on the bytecode engine instead of falling back.
        let p = compile(
            r#"
            find(values: Vec<u64>, start: u64, x: u64): u64 ->
                pos = start,
                while pos > 0 andalso values[pos - 1] > x { pos -= 1 },
                return pos
            .
            build(n: u64): u64 ->
                values: Vec<u64> = vec_new(),
                i: u64 = 0,
                while i < n { vec_push(values, i * 3), i += 1 },
                total: u64 = 0,
                i = 0,
                while i < len(values) { total = (total * 31 + values[i]) % 1000003, i += 1 },
                return total + len(values)
            .
            main(): u64 ->
                values: Vec<u64> = vec_new(),
                i: u64 = 0,
                while i < 8 { vec_push(values, i), i += 1 },
                return find(values, 6, 2) + build(5)
            .
            "#,
        );
        for entry in ["find", "build", "main"] {
            assert!(p.supports_bytecode(entry), "{entry} fell back to MIR");
        }
        let args = [
            Value::Vector {
                elements: (0..8).map(Value::U64).collect(),
                capacity: 8,
            },
            Value::U64(6),
            Value::U64(2),
        ];
        let mir = p.run_with_engine("find", &args, Options::default(), Engine::Mir);
        assert_eq!(mir.reply, Some(Value::U64(3)));
        for engine in [Engine::Bytecode, Engine::BytecodeStack] {
            let fast = p.run_with_engine("find", &args, Options::default(), engine);
            assert_eq!(fast.reply, mir.reply, "{engine:?}");
            assert_eq!(fast.error, None, "{engine:?}");
        }
        let built = p.run("main", &[], Options::default());
        assert_eq!(built.error, None);
    }

    #[test]
    fn record_batches_run_on_bytecode_with_the_same_results_as_mir() {
        let p = compile(include_str!("../../../tests/performance/four-language/kernels.cer"));
        for n in [0, 255, 256, 257, 1031] {
            let result = agree(&p, "alloc_churn", &[Value::U64(n), Value::U64(37)], Options::default());
            assert_eq!(result.error, None);
        }
    }

    #[test]
    fn compact_records_survive_calls_snapshots_and_host_values() {
        let p = compile(
            r#"
            struct Point { x: i64, y: u64, visible: bool, opacity: f32 }
            struct BoxedPoint { point: Point }
            add(points: Vec<Point>, p: Point): Vec<Point> ->
                vec_push(points, p),
                return points
            .
            main(points: Vec<Point>): Vec<Point> ->
                p = points[0],
                p.x = p.x - 1,
                copy = add(points, p),
                // Construct a generic struct with a compact field and read it back.
                wrapper = BoxedPoint { point: copy[1] },
                return add(copy, wrapper.point)
            .
            "#,
        );
        let element = Value::Record(vec![
            Value::I64(i64::MIN + 1),
            Value::U64(u64::MAX),
            Value::Bool(true),
            ScalarKind::F32.value(u64::from((-0.0f32).to_bits())),
        ]);
        let initial = Value::Vector { elements: vec![element].into(), capacity: 1 };
        let result = agree(&p, "main", &[initial], Options::default());
        let Some(Value::Vector { elements, .. }) = result.reply else {
            panic!("expected three points: {result:?}");
        };
        assert_eq!(elements.len(), 3);
        assert_eq!(elements[1], elements[2]);
        let Value::Record(fields) = &elements[1] else { panic!("expected struct"); };
        assert_eq!(fields[0], Value::I64(i64::MIN));
    }

    #[test]
    fn compact_vectors_respect_bounds_and_memory_limits() {
        let p = compile(
            r#"
            struct Point { x: u64 }
            bounds(i: u64): u64 ->
                points: Vec<Point> = vec_new(),
                vec_push(points, Point { x: 1 }),
                return points[i].x
            .
            grow(n: u64): u64 ->
                points: Vec<Point> = vec_new(),
                i: u64 = 0,
                while i < n { vec_push(points, Point { x: i }), i += 1 },
                return len(points)
            .
            "#,
        );
        let result = agree(&p, "bounds", &[Value::U64(1)], Options::default());
        assert!(matches!(result.error, Some(Error::InvalidValue(_))));
        for engine in [Engine::Bytecode, Engine::BytecodeStack] {
            assert!(p.supports_bytecode("grow"));
            let limit = Options { max_memory_bytes: 8 * 1024, ..Options::default() };
            let result = p.run_with_engine("grow", &[Value::U64(1024)], limit, engine);
            assert_eq!(result.error, Some(Error::MemoryExceeded));
            assert!(result.stats.peak_memory_bytes <= 8 * 1024);
        }
    }

    #[test]
    fn cancellation_stops_the_engine_before_completion() {
        let p = compile(
            r#"
            main(): u64 ->
                i: u64 = 0,
                while i < 1000000 { i += 1 },
                return i
            .
            "#,
        );
        assert!(p.supports_bytecode("main"));
        let cancelled = Options {
            cancel: Some(Arc::new(AtomicBool::new(true))),
            ..Options::default()
        };
        let expired = Options {
            deadline: Some(std::time::Instant::now()),
            ..Options::default()
        };
        for engine in [Engine::Bytecode, Engine::BytecodeStack] {
            for (options, expected) in [
                (cancelled.clone(), Error::Cancelled),
                (expired.clone(), Error::DeadlineExceeded),
            ] {
                let outcome = p.run_with_engine("main", &[], options, engine);
                assert_eq!(outcome.error, Some(expected));
                assert_eq!(outcome.reply, None);
            }
        }
    }
}
