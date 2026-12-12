//! Bounded, effect-free Actor handlers that can publish a typed result inline.
//! The ordinary handler path remains responsible for faults and resource limits
//! when a leaf cannot finish.
use super::*;
use celc_async_mir::owned::SegmentExit;
use celc_mir::{
    nested::{Binary, Exit, Function, Op, Unary},
    sum_layout::ValueShape,
};

const MAX_REGISTERS: usize = 32;
const MAX_OPERATIONS: usize = 32;
const MAX_BLOCKS: usize = 8;
const INLINE_FUEL: u32 = 64;

fn acyclic(edges: impl Iterator<Item = [Option<usize>; 2]>) -> bool {
    let pending: Vec<_> = edges
        .map(|edges| {
            edges
                .into_iter()
                .flatten()
                .fold(0u16, |mask, target| mask | (1 << target))
        })
        .collect();
    let mut finished = 0u16;
    for _ in &pending {
        let ready = pending.iter().enumerate().fold(0, |ready, (index, edges)| {
            if edges & !finished == 0 {
                ready | (1 << index)
            } else {
                ready
            }
        });
        if ready == finished {
            break;
        }
        finished = ready;
    }
    finished.count_ones() as usize == pending.len()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Signed,
    Unsigned,
    Bool,
}
impl Kind {
    fn from_shape(shape: &ValueShape) -> Option<Self> {
        match shape {
            ValueShape::I64 => Some(Self::Signed),
            ValueShape::U64 => Some(Self::Unsigned),
            ValueShape::Bool => Some(Self::Bool),
            _ => None,
        }
    }

    fn bits(self, value: &Value) -> Option<u64> {
        match (self, value) {
            (Self::Signed, Value::I64(value)) => Some(*value as u64),
            (Self::Unsigned, Value::U64(value)) => Some(*value),
            (Self::Bool, Value::Bool(value)) => Some(u64::from(*value)),
            _ => None,
        }
    }

    fn value(self, bits: u64) -> Value {
        match self {
            Self::Signed => Value::I64(bits as i64),
            Self::Unsigned => Value::U64(bits),
            Self::Bool => Value::Bool(bits != 0),
        }
    }

    #[inline]
    fn matches_tag(self, tag: u32) -> bool {
        match self {
            Self::Unsigned => tag == owned_async::InlineScalars::TAG_U64,
            Self::Signed => tag == owned_async::InlineScalars::TAG_I64,
            Self::Bool => tag == owned_async::InlineScalars::TAG_BOOL,
        }
    }
}

#[derive(Clone, Copy)]
struct Register {
    index: usize,
    kind: Kind,
}

#[derive(Clone, Copy)]
enum Step {
    Add(usize, usize, usize),
    Sub(usize, usize, usize),
    Mul(usize, usize, usize),
    Binary(usize, Kind, Binary, usize, usize),
    Equal(usize, usize, usize),
    Neg(usize, usize),
    Not(usize, usize),
    BitNot(usize, usize),
    Copy(usize, usize),
    Const(usize, u64),
}

struct StraightLine {
    args: Box<[Register]>,
    struct_arg_len: u8,
    steps: Box<[Step]>,
    out: Box<[Register]>,
    stats: crate::eval::Stats,
}

#[derive(Clone, Copy)]
enum Arithmetic {
    Add,
    Subtract,
    Multiply,
}

/// A single checked update whose other state fields keep their input values.
struct UnsignedUpdate {
    field: usize,
    state_len: usize,
    arithmetic: Arithmetic,
    argument_first: bool,
}

impl UnsignedUpdate {
    fn prepare(code: &StraightLine, state_len: usize) -> Option<Self> {
        #[derive(Clone, Copy)]
        enum Source {
            Input(usize),
            Updated,
        }

        if code.args.len() != state_len + 1
            || code.out.len() != state_len
            || code
                .args
                .iter()
                .chain(&code.out)
                .any(|reg| reg.kind != Kind::Unsigned)
        {
            return None;
        }
        let mut sources = [None; MAX_REGISTERS];
        for (index, register) in code.args.iter().enumerate() {
            sources[register.index] = Some(Source::Input(index));
        }
        let mut operation = None;
        for step in &code.steps {
            let (dest, left, right, arithmetic) = match *step {
                Step::Add(dest, left, right) => (dest, left, right, Arithmetic::Add),
                Step::Sub(dest, left, right) => (dest, left, right, Arithmetic::Subtract),
                Step::Mul(dest, left, right) => (dest, left, right, Arithmetic::Multiply),
                Step::Copy(dest, source) => {
                    sources[dest] = sources[source];
                    continue;
                }
                _ => return None,
            };
            let (Source::Input(left), Source::Input(right)) = (sources[left]?, sources[right]?)
            else {
                return None;
            };
            if operation.replace((left, right, arithmetic)).is_some() {
                return None;
            }
            sources[dest] = Some(Source::Updated);
        }

        let (left, right, arithmetic) = operation?;
        let mut field = None;
        for (index, register) in code.out.iter().enumerate() {
            match sources[register.index]? {
                Source::Input(input) if input == index => {}
                Source::Updated if field.is_none() => field = Some(index),
                _ => return None,
            }
        }
        let field = field?;
        let argument_first = if left == field && right == state_len {
            false
        } else if left == state_len && right == field {
            true
        } else {
            return None;
        };
        Some(Self {
            field,
            state_len,
            arithmetic,
            argument_first,
        })
    }

    #[inline]
    fn apply(&self, state: &mut [Value], args: &[Value]) -> Option<()> {
        let [Value::U64(input)] = args else {
            return None;
        };
        self.apply_u64(state, *input)
    }

    #[inline]
    fn apply_u64(&self, state: &mut [Value], input: u64) -> Option<()> {
        if state.len() != self.state_len || state.iter().any(|slot| !matches!(slot, Value::U64(_)))
        {
            return None;
        }
        let Value::U64(current) = state.get_mut(self.field)? else {
            return None;
        };
        let (left, right) = if self.argument_first {
            (input, *current)
        } else {
            (*current, input)
        };
        *current = match self.arithmetic {
            Arithmetic::Add => left.checked_add(right),
            Arithmetic::Subtract => left.checked_sub(right),
            Arithmetic::Multiply => left.checked_mul(right),
        }?;
        Some(())
    }
}

enum Code {
    StraightLine(StraightLine),
    UnsignedUpdate(UnsignedUpdate, crate::eval::Stats),
    ControlFlow(Arc<owned_async::Executable>),
}

fn fits_limits(stats: &crate::eval::Stats, budget: u32, options: &owned_async::Options) -> bool {
    options.max_depth >= stats.max_depth
        && options.max_memory_bytes >= stats.peak_memory_bytes
        && u64::from(budget) >= stats.fuel_used
}

pub(super) struct Leaf {
    code: Code,
    has_reply: bool,
}

impl Leaf {
    pub(super) fn prepare(
        executable: &Arc<owned_async::Executable>,
        handler: &HandlerContract,
        contract: &ActorTypeContract,
    ) -> Option<Self> {
        let has_reply = handler.output.is_some();
        let single_struct_arg = match handler.arguments.as_slice() {
            [arg] => match &arg.shape {
                ValueShape::Struct { fields, .. }
                    if (1..=4).contains(&fields.len())
                        && fields.iter().all(|(_, s)| Kind::from_shape(s).is_some()) =>
                {
                    Some(fields.len())
                }
                _ => None,
            },
            _ => None,
        };
        if handler
            .output
            .as_ref()
            .is_some_and(|shape| Kind::from_shape(shape).is_none())
            || contract.state.len() > crate::actor::MAX_INLINE_SCALAR_FIELDS
            || contract
                .state
                .iter()
                .any(|field| Kind::from_shape(&field.shape).is_none())
            || (single_struct_arg.is_none()
                && handler
                    .arguments
                    .iter()
                    .any(|field| Kind::from_shape(&field.shape).is_none()))
            || executable.native_enabled()
        {
            return None;
        }

        let segments = executable.program().entry().segments();
        if let [segment] = segments {
            if matches!(segment.exit, SegmentExit::Complete) {
                if let Some(code) = StraightLine::prepare(
                    executable,
                    &segment.function,
                    contract.state.len(),
                    has_reply,
                ) {
                    if !has_reply && code.struct_arg_len == 0 {
                        if let Some(update) = UnsignedUpdate::prepare(&code, contract.state.len()) {
                            return Some(Self {
                                code: Code::UnsignedUpdate(update, code.stats),
                                has_reply,
                            });
                        }
                    }
                    return Some(Self {
                        code: Code::StraightLine(code),
                        has_reply,
                    });
                }
            }
        }
        if single_struct_arg.is_some() {
            return None;
        }

        // With no calls, effects, or heap-backed values, the existing frame can
        // safely execute short control flow before any state is published.
        if segments.len() > MAX_BLOCKS
            || segments
                .iter()
                .map(|segment| segment.function.blocks.len())
                .sum::<usize>()
                > MAX_BLOCKS
            || segments
                .iter()
                .flat_map(|segment| &segment.function.blocks)
                .map(|block| block.operations.len())
                .sum::<usize>()
                > MAX_OPERATIONS
            || !acyclic(segments.iter().map(|segment| match &segment.exit {
                SegmentExit::Jump { next, .. } => [Some(*next), None],
                SegmentExit::Branch { yes, no, .. } => [Some(yes.target), Some(no.target)],
                _ => [None, None],
            }))
            || segments.iter().any(|segment| {
                !matches!(
                    segment.exit,
                    SegmentExit::Complete | SegmentExit::Jump { .. } | SegmentExit::Branch { .. }
                ) || segment.function.kinds.len() > MAX_REGISTERS
                    || !acyclic(
                        segment
                            .function
                            .blocks
                            .iter()
                            .map(|block| match &block.exit {
                                Some(Exit::Jump(target)) => [Some(target.0), None],
                                Some(Exit::Branch { yes, no, .. }) => [Some(yes.0), Some(no.0)],
                                _ => [None, None],
                            }),
                    )
                    || segment.function.kinds.iter().any(|shape| match shape {
                        ValueShape::Struct { fields, .. } => fields
                            .iter()
                            .any(|(_, field)| Kind::from_shape(field).is_none()),
                        scalar => Kind::from_shape(scalar).is_none(),
                    })
                    || segment
                        .function
                        .blocks
                        .iter()
                        .flat_map(|block| &block.operations)
                        .any(|op| {
                            !matches!(
                                op,
                                Op::Binary { .. }
                                    | Op::Equal { .. }
                                    | Op::Unary { .. }
                                    | Op::Clone { .. }
                                    | Op::Record { .. }
                                    | Op::Const {
                                        value: Value::I64(_) | Value::U64(_) | Value::Bool(_),
                                        ..
                                    }
                            )
                        })
            })
        {
            return None;
        }

        Some(Self {
            code: Code::ControlFlow(Arc::clone(executable)),
            has_reply,
        })
    }

    pub(super) fn eval(
        &self,
        image: &Arc<CodeImage>,
        state: &mut [Value],
        args: &[Value],
        budget: u32,
        options: &owned_async::Options,
    ) -> Option<(Option<Value>, crate::eval::Stats)> {
        if options.shared.is_some() {
            return None;
        }

        match &self.code {
            Code::UnsignedUpdate(update, stats) => {
                if !fits_limits(stats, budget, options) {
                    return None;
                }
                update.apply(state, args)?;
                Some((None, *stats))
            }
            Code::StraightLine(code) => {
                if !fits_limits(&code.stats, budget, options) {
                    return None;
                }
                let regs = code.eval_slices(state, args)?;
                let mut output = code
                    .out
                    .iter()
                    .map(|register| register.kind.value(regs[register.index]));
                let reply = self.has_reply.then(|| output.next()).flatten();
                for (slot, value) in state.iter_mut().zip(output) {
                    *slot = value;
                }
                Some((reply, code.stats))
            }
            Code::ControlFlow(executable) => {
                let parameters: Vec<_> = state.iter().chain(args).cloned().collect();
                let mut frame = owned_async::Frame::with_executable(
                    Arc::clone(image),
                    Arc::clone(executable),
                    &parameters,
                    options.clone(),
                )
                .ok()?;
                let owned_async::Poll::Complete(Some(Value::Record(mut output))) =
                    frame.poll(budget.min(INLINE_FUEL))
                else {
                    return None;
                };
                let fields = state.len() + usize::from(self.has_reply);
                if output.len() != fields.max(1) {
                    return None;
                }
                output.truncate(fields);
                let mut output = output.into_iter();
                let reply = self.has_reply.then(|| output.next()).flatten();
                for (slot, value) in state.iter_mut().zip(output) {
                    *slot = value;
                }
                Some((
                    reply,
                    crate::eval::Stats {
                        backend: "actor-scalar-leaf",
                        ..frame.statistics()
                    },
                ))
            }
        }
    }

    pub(super) fn eval_reply(
        &self,
        image: &Arc<CodeImage>,
        state: &mut [Value],
        args: &[Value],
        options: &owned_async::Options,
    ) -> Option<(Value, crate::eval::Stats)> {
        if !self.has_reply {
            return None;
        }
        let (reply, stats) = self.eval(image, state, args, INLINE_FUEL, options)?;
        Some((reply?, stats))
    }

    #[inline]
    pub(super) fn run(
        &self,
        image: &Arc<CodeImage>,
        hot: &mut HotState,
        args: &[Value],
        budget: u32,
        options: &owned_async::Options,
    ) -> Option<crate::eval::Stats> {
        if self.has_reply || options.cancel.is_some() || options.deadline.is_some() {
            return None;
        }
        let (_, stats) = self.eval(image, &mut hot.values, args, budget, options)?;
        hot.dirty = true;
        Some(stats)
    }

    #[inline]
    pub(super) fn run_u64(
        &self,
        image: &Arc<CodeImage>,
        hot: &mut HotState,
        arg: u64,
        budget: u32,
        options: &owned_async::Options,
    ) -> Option<crate::eval::Stats> {
        if self.has_reply || options.cancel.is_some() || options.deadline.is_some() || options.shared.is_some() {
            return None;
        }
        if let Code::UnsignedUpdate(update, stats) = &self.code {
            if !fits_limits(stats, budget, options) {
                return None;
            }
            update.apply_u64(&mut hot.values, arg)?;
            hot.dirty = true;
            return Some(*stats);
        }
        let args = [Value::U64(arg)];
        let (_, stats) = self.eval(image, &mut hot.values, &args, budget, options)?;
        hot.dirty = true;
        Some(stats)
    }

    #[inline]
    pub(super) fn run_scalars(
        &self,
        hot: &mut HotState,
        scalars: owned_async::InlineScalars,
        budget: u32,
        options: &owned_async::Options,
    ) -> Option<crate::eval::Stats> {
        if self.has_reply || options.cancel.is_some() || options.deadline.is_some() || options.shared.is_some() {
            return None;
        }
        match &self.code {
            Code::UnsignedUpdate(update, stats) => {
                let arg = scalars.single_u64()?;
                if !fits_limits(stats, budget, options) {
                    return None;
                }
                update.apply_u64(&mut hot.values, arg)?;
                hot.dirty = true;
                Some(*stats)
            }
            Code::StraightLine(code) => {
                if !fits_limits(&code.stats, budget, options) {
                    return None;
                }
                let regs = code.eval_scalars(&hot.values, scalars)?;
                for (slot, register) in hot.values.iter_mut().zip(code.out.iter()) {
                    *slot = register.kind.value(regs[register.index]);
                }
                hot.dirty = true;
                Some(code.stats)
            }
            Code::ControlFlow(_) => None,
        }
    }
}

impl StraightLine {
    fn prepare(
        executable: &Arc<owned_async::Executable>,
        function: &Function,
        state_len: usize,
        has_reply: bool,
    ) -> Option<Self> {
        let [block] = function.blocks.as_slice() else {
            return None;
        };
        if function.kinds.len() > MAX_REGISTERS || block.operations.len() > MAX_OPERATIONS {
            return None;
        }
        let (Op::Record { dest, fields }, prefix) = block.operations.split_last()? else {
            return None;
        };
        let fields_len = state_len + usize::from(has_reply);
        if block.exit != Some(Exit::Return(*dest)) || fields.len() != fields_len.max(1) {
            return None;
        }
        let struct_param = if function.parameters.len() == state_len + 1 {
            let param_reg = function.parameters[state_len];
            match function.kinds.get(param_reg.0)? {
                ValueShape::Struct { fields: sfields, .. }
                    if (1..=4).contains(&sfields.len()) =>
                {
                    let kinds = sfields
                        .iter()
                        .map(|(_, s)| Kind::from_shape(s))
                        .collect::<Option<Vec<_>>>()?;
                    Some((param_reg, kinds))
                }
                _ => None,
            }
        } else {
            None
        };
        let struct_reg = struct_param.as_ref().map(|(reg, _)| reg.0);
        let field_base = function.kinds.len();
        let extra_slots = struct_param.as_ref().map_or(0, |(_, kinds)| kinds.len());
        if field_base + extra_slots > MAX_REGISTERS
            || function.kinds.iter().enumerate().any(|(index, kind)| {
                index != dest.0 && Some(index) != struct_reg && Kind::from_shape(kind).is_none()
            })
        {
            return None;
        }
        let register = |index: usize| {
            Some(Register {
                index,
                kind: Kind::from_shape(function.kinds.get(index)?)?,
            })
        };
        let (args, struct_arg_len) = if let Some((_, field_kinds)) = &struct_param {
            let mut list = Vec::with_capacity(state_len + field_kinds.len());
            for reg in &function.parameters[..state_len] {
                list.push(register(reg.0)?);
            }
            for (i, &kind) in field_kinds.iter().enumerate() {
                list.push(Register {
                    index: field_base + i,
                    kind,
                });
            }
            (list.into_boxed_slice(), field_kinds.len() as u8)
        } else {
            let list = function
                .parameters
                .iter()
                .map(|reg| register(reg.0))
                .collect::<Option<Box<[_]>>>()?;
            (list, 0u8)
        };
        let out = fields
            .iter()
            .map(|reg| register(reg.0))
            .collect::<Option<Box<[_]>>>()?;
        let steps = prefix
            .iter()
            .map(|op| {
                Some(match op {
                    Op::Field {
                        dest,
                        source,
                        index,
                    } if Some(source.0) == struct_reg && *index < usize::from(struct_arg_len) => {
                        let _ = register(dest.0)?;
                        Step::Copy(dest.0, field_base + *index)
                    }
                    Op::Binary {
                        dest,
                        op,
                        left,
                        right,
                    } => match (register(left.0)?.kind, op) {
                        (Kind::Unsigned, Binary::Add) => Step::Add(dest.0, left.0, right.0),
                        (Kind::Unsigned, Binary::Subtract) => Step::Sub(dest.0, left.0, right.0),
                        (Kind::Unsigned, Binary::Multiply) => Step::Mul(dest.0, left.0, right.0),
                        (kind, op) => Step::Binary(dest.0, kind, *op, left.0, right.0),
                    },
                    Op::Equal { dest, left, right } => Step::Equal(dest.0, left.0, right.0),
                    Op::Unary {
                        dest,
                        op: Unary::Neg,
                        value,
                    } => Step::Neg(dest.0, value.0),
                    Op::Unary {
                        dest,
                        op: Unary::Not,
                        value,
                    } => Step::Not(dest.0, value.0),
                    Op::Unary {
                        dest,
                        op: Unary::BitNot,
                        value,
                    } => Step::BitNot(dest.0, value.0),
                    Op::Clone { dest, source } => {
                        let _ = register(source.0)?;
                        Step::Copy(dest.0, source.0)
                    }
                    Op::Const { dest, value } => {
                        Step::Const(dest.0, register(dest.0)?.kind.bits(value)?)
                    }
                    _ => return None,
                })
            })
            .collect::<Option<Box<[_]>>>()?;
        let mut code = Self {
            args,
            struct_arg_len,
            out,
            steps,
            stats: Default::default(),
        };

        // This path has fixed control flow and scalar storage widths. Calibrate
        // its accounting with the ordinary frame before accepting the shortcut.
        let parameters: Vec<_> = if struct_arg_len > 0 {
            let mut params: Vec<_> = code.args[..state_len]
                .iter()
                .map(|reg| reg.kind.value(0))
                .collect();
            let struct_fields: Vec<_> = code.args[state_len..]
                .iter()
                .map(|reg| reg.kind.value(0))
                .collect();
            params.push(Value::Record(struct_fields));
            params
        } else {
            code.args.iter().map(|reg| reg.kind.value(0)).collect()
        };
        let mut frame = owned_async::Frame::with_executable(
            Arc::new(CodeImage::new(0, [0; 32], 0, ())),
            Arc::clone(executable),
            &parameters,
            Default::default(),
        )
        .ok()?;
        let owned_async::Poll::Complete(Some(Value::Record(expected))) = frame.poll(512) else {
            return None;
        };
        let regs = code.eval_slices(&parameters[..state_len], &parameters[state_len..])?;
        let actual = code.out.iter().map(|reg| reg.kind.value(regs[reg.index]));
        if !expected.into_iter().eq(actual) {
            return None;
        }
        let backend = if code
            .args
            .iter()
            .chain(&code.out)
            .all(|reg| reg.kind == Kind::Unsigned)
        {
            "actor-u64-leaf"
        } else {
            "actor-scalar-leaf"
        };
        code.stats = crate::eval::Stats {
            backend,
            jit_frames: "",
            ..frame.statistics()
        };
        Some(code)
    }

    fn eval_slices(&self, state: &[Value], args: &[Value]) -> Option<[u64; MAX_REGISTERS]> {
        let mut registers = [0; MAX_REGISTERS];
        let payload: &[Value] = if self.struct_arg_len > 0 {
            let [Value::Record(fields)] = args else {
                return None;
            };
            if fields.len() != usize::from(self.struct_arg_len) {
                return None;
            }
            fields.as_slice()
        } else {
            args
        };
        if state.len() + payload.len() != self.args.len() {
            return None;
        }
        for (reg, value) in self.args.iter().zip(state.iter().chain(payload.iter())) {
            registers[reg.index] = reg.kind.bits(value)?;
        }
        self.run_steps(registers)
    }

    #[inline]
    fn eval_scalars(
        &self,
        state: &[Value],
        scalars: owned_async::InlineScalars,
    ) -> Option<[u64; MAX_REGISTERS]> {
        if (self.struct_arg_len > 0) != scalars.is_record() {
            return None;
        }
        let n = scalars.len();
        if state.len() + n != self.args.len() {
            return None;
        }
        let mut registers = [0; MAX_REGISTERS];
        for (reg, value) in self.args[..state.len()].iter().zip(state.iter()) {
            registers[reg.index] = reg.kind.bits(value)?;
        }
        for (i, reg) in self.args[state.len()..].iter().enumerate() {
            if !reg.kind.matches_tag(scalars.tag_at(i)) {
                return None;
            }
            registers[reg.index] = scalars.values[i];
        }
        self.run_steps(registers)
    }

    #[inline]
    fn run_steps(&self, mut registers: [u64; MAX_REGISTERS]) -> Option<[u64; MAX_REGISTERS]> {
        for step in &self.steps {
            match *step {
                Step::Add(dest, a, b) => {
                    registers[dest] = registers[a].checked_add(registers[b])?
                }
                Step::Sub(dest, a, b) => {
                    registers[dest] = registers[a].checked_sub(registers[b])?
                }
                Step::Mul(dest, a, b) => {
                    registers[dest] = registers[a].checked_mul(registers[b])?
                }
                Step::Binary(dest, kind, op, a, b) => {
                    let (a, b) = (registers[a], registers[b]);
                    registers[dest] = match kind {
                        Kind::Signed => crate::checked_integer_binary!(
                            op,
                            a as i64,
                            b as i64,
                            |n| n as u64,
                            u64::from
                        ),
                        Kind::Unsigned => {
                            crate::checked_integer_binary!(op, a, b, |n| n, u64::from)
                        }
                        Kind::Bool if op == Binary::NotEqual => Some(u64::from(a != b)),
                        Kind::Bool => None,
                    }?;
                }
                Step::Equal(dest, a, b) => {
                    registers[dest] = u64::from(registers[a] == registers[b])
                }
                Step::Neg(dest, source) => {
                    registers[dest] = (registers[source] as i64).checked_neg()? as u64
                }
                Step::Not(dest, source) => registers[dest] = u64::from(registers[source] == 0),
                Step::BitNot(dest, source) => registers[dest] = !registers[source],
                Step::Copy(dest, source) => registers[dest] = registers[source],
                Step::Const(dest, value) => registers[dest] = value,
            }
        }
        Some(registers)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unsigned_update_preserves_other_fields_and_rolls_back_arithmetic_fault() {
        let source = celc_parser::parse(
            "actor Room { state { total:u64=0, done:u64=0 } \
             on Push(v:u64) { state.total += v; } \
             on Reverse(v:u64) { state.total = v - state.total; } }",
        )
        .unwrap();
        let plan = Plan::compile(&source, "Room", 1).unwrap();
        let field = plan
            .contract
            .state
            .iter()
            .position(|field| field.name == "total")
            .unwrap();
        let image = Arc::new(CodeImage::new(0, [0; 32], 1, ()));
        let mut initial = vec![Value::U64(87); 2];
        initial[field] = Value::U64(41);

        for (name, argument, result, faulting_argument) in
            [("Push", 1, 42, u64::MAX), ("Reverse", 45, 4, 40)]
        {
            let handler = plan
                .contract
                .handlers
                .iter()
                .find(|h| h.name == name)
                .unwrap();
            let leaf = plan.leaf(handler.id).unwrap();
            let Code::UnsignedUpdate(_, stats) = &leaf.code else {
                panic!("{name} should use the in-place update");
            };
            let mut hot = HotState::new(0, Arc::clone(&plan.initial_state), initial.clone(), false);
            let options = owned_async::Options::default();
            let fuel = u32::try_from(stats.fuel_used).unwrap();

            assert!(leaf
                .run(
                    &image,
                    &mut hot,
                    &[Value::U64(argument)],
                    fuel - 1,
                    &options
                )
                .is_none());
            assert!(leaf
                .run(
                    &image,
                    &mut hot,
                    &[Value::U64(faulting_argument)],
                    fuel,
                    &options
                )
                .is_none());
            assert_eq!(hot.values, initial);
            assert!(!hot.dirty);

            assert_eq!(
                leaf.run(&image, &mut hot, &[Value::U64(argument)], fuel, &options),
                Some(*stats)
            );
            let mut expected = initial.clone();
            expected[field] = Value::U64(result);
            assert_eq!(hot.values, expected);
            assert!(hot.dirty);
        }
    }
}
