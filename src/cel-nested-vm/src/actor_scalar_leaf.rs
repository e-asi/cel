//! Bounded, effect-free Actor handlers that can publish a typed result inline.
//! The ordinary handler path remains responsible for faults and resource limits
//! when a leaf cannot finish.
use super::*;
use celc_async_mir::owned::SegmentExit;
use celc_mir::{
    nested::{Binary, Exit, Function, Op, Unary},
    sum_layout::{SumVariant, ValueShape},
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
                .fold(0u32, |mask, target| mask | (1u32 << target))
        })
        .collect();
    let mut finished = 0u32;
    for _ in &pending {
        let ready = pending.iter().enumerate().fold(0, |ready, (index, edges)| {
            if edges & !finished == 0 {
                ready | (1u32 << index)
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
                ) || segment.function.blocks.iter().any(|b| b.fault_target.is_some()) || segment.function.kinds.len() > MAX_REGISTERS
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
        let (reply, stats, _) = self.eval_reply_checked(image, state, args, options)?;
        Some((reply, stats))
    }

    /// Evaluates a scalar reply leaf and checks `options.deadline` / `options.cancel`
    /// BEFORE committing new scalar values into `state`, ensuring zero partial mutation
    /// on timeout/cancellation/fault without heap allocation for small scalar state.
    pub(super) fn eval_reply_checked(
        &self,
        image: &Arc<CodeImage>,
        state: &mut [Value],
        args: &[Value],
        options: &owned_async::Options,
    ) -> Option<(Value, crate::eval::Stats, bool)> {
        if !self.has_reply || options.shared.is_some() {
            return None;
        }
        match &self.code {
            Code::UnsignedUpdate(_, _) => None,
            Code::StraightLine(code) => {
                if !fits_limits(&code.stats, INLINE_FUEL, options) {
                    return None;
                }
                let regs = code.eval_slices(state, args)?;
                if options.deadline.is_some_and(|at| std::time::Instant::now() >= at)
                    || options
                        .cancel
                        .as_ref()
                        .is_some_and(|c| c.load(std::sync::atomic::Ordering::Acquire))
                {
                    return None;
                }
                let mut output = code
                    .out
                    .iter()
                    .map(|register| register.kind.value(regs[register.index]));
                let reply = output.next()?;
                let mut modified = false;
                for (slot, value) in state.iter_mut().zip(output) {
                    if *slot != value {
                        *slot = value;
                        modified = true;
                    }
                }
                Some((reply, code.stats, modified))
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
                    frame.poll(INLINE_FUEL)
                else {
                    return None;
                };
                if options.deadline.is_some_and(|at| std::time::Instant::now() >= at)
                    || options
                        .cancel
                        .as_ref()
                        .is_some_and(|c| c.load(std::sync::atomic::Ordering::Acquire))
                {
                    return None;
                }
                let fields = state.len() + 1;
                if output.len() != fields.max(1) {
                    return None;
                }
                output.truncate(fields);
                let mut output = output.into_iter();
                let reply = output.next()?;
                let mut modified = false;
                for (slot, value) in state.iter_mut().zip(output) {
                    if *slot != value {
                        *slot = value;
                        modified = true;
                    }
                }
                Some((
                    reply,
                    crate::eval::Stats {
                        backend: "actor-scalar-leaf",
                        ..frame.statistics()
                    },
                    modified,
                ))
            }
        }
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
        hot.state_modified = true;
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
            hot.state_modified = true;
            return Some(*stats);
        }
        let args = [Value::U64(arg)];
        let (_, stats) = self.eval(image, &mut hot.values, &args, budget, options)?;
        hot.dirty = true;
        hot.state_modified = true;
        Some(stats)
    }

    #[inline]
    pub(super) fn run_u64_batch(
        &self,
        image: &Arc<CodeImage>,
        hot: &mut HotState,
        first: u64,
        budget: u32,
        max_batch: u32,
        options: &owned_async::Options,
        mut next_u64: impl FnMut() -> Option<u64>,
    ) -> Result<(u32, crate::eval::Stats, Option<u64>), u64> {
        if self.has_reply || options.cancel.is_some() || options.deadline.is_some() || options.shared.is_some() {
            return Err(first);
        }
        let max_batch = max_batch.max(1);
        if let Code::UnsignedUpdate(update, per_stats) = &self.code {
            let per_fuel = per_stats.fuel_used.max(1);
            if !fits_limits(per_stats, budget, options) {
                return Err(first);
            }
            if hot.values.len() != update.state_len
                || hot.values.iter().any(|slot| !matches!(slot, Value::U64(_)))
            {
                return Err(first);
            }
            let Some(&Value::U64(mut cur_state)) = hot.values.get(update.field) else {
                return Err(first);
            };
            let mut processed = 0u32;
            let mut total_fuel = 0u64;
            let mut cur_arg = first;
            let mut leftover = None;
            loop {
                let (left, right) = if update.argument_first {
                    (cur_arg, cur_state)
                } else {
                    (cur_state, cur_arg)
                };
                let next_val = match update.arithmetic {
                    Arithmetic::Add => left.checked_add(right),
                    Arithmetic::Subtract => left.checked_sub(right),
                    Arithmetic::Multiply => left.checked_mul(right),
                };
                let Some(next_val) = next_val else {
                    if processed == 0 {
                        return Err(cur_arg);
                    }
                    leftover = Some(cur_arg);
                    break;
                };
                cur_state = next_val;
                processed += 1;
                total_fuel = total_fuel.saturating_add(per_fuel);
                if processed >= max_batch || total_fuel.saturating_add(per_fuel) > u64::from(budget) {
                    break;
                }
                let Some(nxt) = next_u64() else {
                    break;
                };
                cur_arg = nxt;
            }
            hot.values[update.field] = Value::U64(cur_state);
            hot.dirty = true;
            hot.state_modified = true;
            let mut stats = *per_stats;
            stats.fuel_used = total_fuel;
            return Ok((processed, stats, leftover));
        }
        let mut processed = 0u32;
        let mut total_stats = crate::eval::Stats::default();
        let mut rem_budget = budget;
        let mut cur_arg = first;
        let mut leftover = None;
        loop {
            let args = [Value::U64(cur_arg)];
            let Some((_, st)) = self.eval(image, &mut hot.values, &args, rem_budget, options) else {
                if processed == 0 {
                    return Err(cur_arg);
                }
                leftover = Some(cur_arg);
                break;
            };
            processed += 1;
            let used = st.fuel_used.max(1);
            if processed == 1 {
                total_stats = st;
            } else {
                total_stats.merge_usage(&st);
            }
            rem_budget = rem_budget.saturating_sub(used.min(u64::from(u32::MAX)) as u32);
            if processed >= max_batch || rem_budget == 0 {
                break;
            }
            let Some(nxt) = next_u64() else {
                break;
            };
            cur_arg = nxt;
        }
        hot.dirty = true;
        hot.state_modified = true;
        Ok((processed, total_stats, leftover))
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
                hot.state_modified = true;
            hot.state_modified = true;
        hot.state_modified = true;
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
                hot.state_modified = true;
            hot.state_modified = true;
        hot.state_modified = true;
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
        if block.fault_target.is_some() || function.kinds.len() > MAX_REGISTERS || block.operations.len() > MAX_OPERATIONS {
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
            "actor Room { state { total:u64=0, done:u64=0 } Push(v:u64) -> state.total += v . Reverse(v:u64) -> state.total = v - state.total . }",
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


const MAX_SEND_REGS: usize = 48;
const MAX_SEND_BLOCKS: usize = 32;
const MAX_SEND_OPS: usize = 64;

#[derive(Clone, Copy, PartialEq, Eq)]
enum RefKind {
    ActorRef,
    OptionActorRef,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SendStateSlot {
    Scalar(Kind, usize),
    Ref(RefKind, usize),
}

#[derive(Clone, Copy)]
enum SendRegClass {
    Scalar(Kind),
    Ref(RefKind),
    ReturnRecord,
}

fn is_actor_ref_shape(shape: &ValueShape) -> bool {
    matches!(
        shape,
        ValueShape::Struct { fields, .. }
            if fields.len() == 2
                && matches!(fields[0].1, ValueShape::U64)
                && matches!(fields[1].1, ValueShape::U64)
    )
}

fn ref_kind_of(shape: &ValueShape) -> Option<RefKind> {
    if is_actor_ref_shape(shape) {
        Some(RefKind::ActorRef)
    } else if let ValueShape::Option(inner) = shape {
        is_actor_ref_shape(inner).then_some(RefKind::OptionActorRef)
    } else {
        None
    }
}

#[inline]
fn extract_actor_ref_val(value: &Value) -> Option<(u64, u64)> {
    let Value::Record(fields) = value else {
        return None;
    };
    let [Value::U64(domain), Value::U64(slot)] = fields.as_slice() else {
        return None;
    };
    Some((*domain, *slot))
}

#[inline]
fn load_ref_state(kind: RefKind, value: &Value) -> Option<Option<(u64, u64)>> {
    match kind {
        RefKind::ActorRef => extract_actor_ref_val(value).map(Some),
        RefKind::OptionActorRef => match value {
            Value::None => Some(None),
            Value::Some(inner) => extract_actor_ref_val(inner).map(Some),
            _ => None,
        },
    }
}

#[inline]
fn kind_inline_tag(kind: Kind) -> u32 {
    match kind {
        Kind::Unsigned => owned_async::InlineScalars::TAG_U64,
        Kind::Signed => owned_async::InlineScalars::TAG_I64,
        Kind::Bool => owned_async::InlineScalars::TAG_BOOL,
    }
}

enum SendStep {
    Const(usize, u64),
    Copy(usize, usize),
    CopyRef(usize, usize),
    Add(usize, usize, usize),
    Sub(usize, usize, usize),
    Binary(usize, Kind, Binary, usize, usize),
    Equal(usize, usize, usize),
    Neg(usize, usize),
    Not(usize, usize),
    BitNot(usize, usize),
    TestSome(usize, usize),
    TestNone(usize, usize),
    ExtractSome(usize, usize),
    Phi(usize, Box<[(usize, usize)]>),
    PhiRef(usize, Box<[(usize, usize)]>),
    DirectSend {
        callee: Box<str>,
        target: usize,
        arg_regs: [usize; 4],
        arg_meta: u32,
        arg_len: u8,
    },
}

enum SendExit {
    Jump(usize),
    Branch { cond: usize, yes: usize, no: usize },
    Return(Box<[(usize, Kind, usize)]>),
    Trap,
}

struct SendBlock {
    steps: Box<[SendStep]>,
    exit: SendExit,
}

/// Bounded acyclic fire-and-forget handler that reads scalar and pass-through
/// `ActorRef`/`Option<ActorRef>` state and may emit scalar `DirectSend` calls
/// without allocating a VM `Frame`, cloning `ActorRef` state, or building a
/// return `Value::Record`.
pub(super) struct DirectSendLeaf {
    state_slots: Box<[SendStateSlot]>,
    arg_regs: Box<[Register]>,
    blocks: Box<[SendBlock]>,
    min_fuel: u64,
}

impl DirectSendLeaf {
    pub(super) fn prepare(
        executable: &Arc<owned_async::Executable>,
        handler: &HandlerContract,
        contract: &ActorTypeContract,
    ) -> Option<Self> {
        if handler.output.is_some()
            || executable.native_enabled()
            || handler.arguments.is_empty()
            || handler.arguments.len() > 4
        {
            return None;
        }
        let segments = executable.program().entry().segments();
        let [segment] = segments else {
            return None;
        };
        if !matches!(segment.exit, SegmentExit::Complete) {
            return None;
        }
        let f = &segment.function;
        let state_len = contract.state.len();
        if f.parameters.len() != state_len + handler.arguments.len()
            || f.blocks.iter().any(|b| b.fault_target.is_some())
            || f.kinds.len() > MAX_SEND_REGS
            || f.blocks.len() > MAX_SEND_BLOCKS
        {
            return None;
        }
        let total_ops: usize = f.blocks.iter().map(|b| b.operations.len()).sum();
        if total_ops > MAX_SEND_OPS {
            return None;
        }
        if !acyclic(f.blocks.iter().map(|b| match &b.exit {
            Some(Exit::Jump(t)) => [Some(t.0), None],
            Some(Exit::Branch { yes, no, .. }) => [Some(yes.0), Some(no.0)],
            _ => [None, None],
        })) {
            return None;
        }

        // Identify state slots (scalar or ActorRef / Option<ActorRef>).
        let mut state_slots = Vec::with_capacity(state_len);
        for (i, field) in contract.state.iter().enumerate() {
            let reg = f.parameters[i].0;
            if let Some(kind) = Kind::from_shape(&field.shape) {
                state_slots.push(SendStateSlot::Scalar(kind, reg));
            } else {
                state_slots.push(SendStateSlot::Ref(ref_kind_of(&field.shape)?, reg));
            }
        }
        // Arguments must all be scalars.
        let mut arg_regs = Vec::with_capacity(handler.arguments.len());
        for (j, arg) in handler.arguments.iter().enumerate() {
            let kind = Kind::from_shape(&arg.shape)?;
            arg_regs.push(Register {
                index: f.parameters[state_len + j].0,
                kind,
            });
        }

        // Collect return-record registers so only those may have composite state-tuple shapes.
        let mut ret_records = std::collections::HashMap::<usize, &[celc_mir::nested::Reg]>::new();
        for b in &f.blocks {
            if let Some(Exit::Return(ret_reg)) = b.exit {
                let mut found = false;
                for op in &b.operations {
                    if let Op::Record { dest, fields } = op {
                        if *dest == ret_reg {
                            ret_records.insert(dest.0, fields.as_slice());
                            found = true;
                        }
                    }
                }
                if !found {
                    return None;
                }
            }
        }
        if ret_records.is_empty() {
            return None;
        }

        // Classify every register.
        let mut classes = Vec::with_capacity(f.kinds.len());
        for (idx, shape) in f.kinds.iter().enumerate() {
            if ret_records.contains_key(&idx) {
                classes.push(SendRegClass::ReturnRecord);
            } else if let Some(kind) = Kind::from_shape(shape) {
                classes.push(SendRegClass::Scalar(kind));
            } else {
                classes.push(SendRegClass::Ref(ref_kind_of(shape)?));
            }
        }

        // Track pass-through provenance for Ref state fields (in topological/iterative pass).
        let mut ref_origin = [None::<usize>; MAX_SEND_REGS];
        for (i, slot) in state_slots.iter().enumerate() {
            if let SendStateSlot::Ref(_, reg) = *slot {
                ref_origin[reg] = Some(i);
            }
        }
        for _ in 0..f.blocks.len().max(1) {
            let mut changed = false;
            for b in &f.blocks {
                for op in &b.operations {
                    match op {
                        Op::Clone { dest, source } => {
                            if let Some(orig) = ref_origin[source.0] {
                                if ref_origin[dest.0] != Some(orig) {
                                    ref_origin[dest.0] = Some(orig);
                                    changed = true;
                                }
                            }
                        }
                        Op::Phi { dest, sources } => {
                            if matches!(classes[dest.0], SendRegClass::Ref(_)) {
                                let first = sources.first().and_then(|(_, r)| ref_origin[r.0]);
                                if let Some(orig) = first {
                                    if sources.iter().all(|(_, r)| ref_origin[r.0] == Some(orig))
                                        && ref_origin[dest.0] != Some(orig)
                                    {
                                        ref_origin[dest.0] = Some(orig);
                                        changed = true;
                                    }
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
            if !changed {
                break;
            }
        }

        // Verify no faulting op can execute after any DirectSend (so fallback is atomic).
        let mut block_has_send = vec![false; f.blocks.len()];
        let mut block_has_fault_op = vec![false; f.blocks.len()];
        let is_faulting = |op: &Op| -> bool {
            matches!(
                op,
                Op::Binary {
                    op: Binary::Add
                        | Binary::Subtract
                        | Binary::Multiply
                        | Binary::Divide
                        | Binary::Remainder
                        | Binary::Bits(
                            celc_parser::bitwise::Bitwise::Left
                                | celc_parser::bitwise::Bitwise::Right
                        ),
                    ..
                } | Op::Unary { op: Unary::Neg, .. }
                    | Op::Extract { .. }
            )
        };
        for (bi, b) in f.blocks.iter().enumerate() {
            let mut seen_send = false;
            for op in &b.operations {
                if is_faulting(op) {
                    if seen_send {
                        return None;
                    }
                    block_has_fault_op[bi] = true;
                }
                if matches!(op, Op::CallUnit { name, .. } if celc_async_mir::owned::is_direct_send(name)) {
                    if seen_send {
                        return None;
                    }
                    seen_send = true;
                    block_has_send[bi] = true;
                }
            }
        }
        // Propagate "after send" across CFG edges; reject if any reachable successor has a faulting op or another send.
        let mut after_send = vec![false; f.blocks.len()];
        for _ in 0..f.blocks.len() {
            for (bi, b) in f.blocks.iter().enumerate() {
                if block_has_send[bi] || after_send[bi] {
                    let targets = match &b.exit {
                        Some(Exit::Jump(t)) => [Some(t.0), None],
                        Some(Exit::Branch { yes, no, .. }) => [Some(yes.0), Some(no.0)],
                        _ => [None, None],
                    };
                    for t in targets.into_iter().flatten() {
                        if block_has_fault_op[t] || block_has_send[t] {
                            return None;
                        }
                        after_send[t] = true;
                    }
                }
            }
        }
        for (bi, b) in f.blocks.iter().enumerate() {
            if (block_has_send[bi] || after_send[bi]) && matches!(b.exit, Some(Exit::Trap)) {
                return None;
            }
        }

        let mut compiled_blocks = Vec::with_capacity(f.blocks.len());
        let mut saw_any_send = false;
        for b in &f.blocks {
            let mut steps = Vec::with_capacity(b.operations.len());
            for op in &b.operations {
                match op {
                    Op::Record { dest, .. } if ret_records.contains_key(&dest.0) => {}
                    Op::Const { dest, value } => {
                        let SendRegClass::Scalar(kind) = classes[dest.0] else {
                            return None;
                        };
                        let bits = kind.bits(value)?;
                        steps.push(SendStep::Const(dest.0, bits));
                    }
                    Op::Clone { dest, source } => match (classes[dest.0], classes[source.0]) {
                        (SendRegClass::Scalar(_), SendRegClass::Scalar(_)) => {
                            steps.push(SendStep::Copy(dest.0, source.0));
                        }
                        (SendRegClass::Ref(_), SendRegClass::Ref(_)) => {
                            steps.push(SendStep::CopyRef(dest.0, source.0));
                        }
                        _ => return None,
                    },
                    Op::Binary { dest, op, left, right } => {
                        let SendRegClass::Scalar(kind) = classes[left.0] else {
                            return None;
                        };
                        let SendRegClass::Scalar(_) = classes[dest.0] else {
                            return None;
                        };
                        match (kind, op) {
                            (Kind::Unsigned, Binary::Add) => steps.push(SendStep::Add(dest.0, left.0, right.0)),
                            (Kind::Unsigned, Binary::Subtract) => steps.push(SendStep::Sub(dest.0, left.0, right.0)),
                            _ => steps.push(SendStep::Binary(dest.0, kind, *op, left.0, right.0)),
                        }
                    }
                    Op::Equal { dest, left, right } => {
                        let (SendRegClass::Scalar(_), SendRegClass::Scalar(_), SendRegClass::Scalar(_)) =
                            (classes[dest.0], classes[left.0], classes[right.0])
                        else {
                            return None;
                        };
                        steps.push(SendStep::Equal(dest.0, left.0, right.0));
                    }
                    Op::Unary { dest, op, value } => {
                        let (SendRegClass::Scalar(_), SendRegClass::Scalar(_)) =
                            (classes[dest.0], classes[value.0])
                        else {
                            return None;
                        };
                        match op {
                            Unary::Neg => steps.push(SendStep::Neg(dest.0, value.0)),
                            Unary::Not => steps.push(SendStep::Not(dest.0, value.0)),
                            Unary::BitNot => steps.push(SendStep::BitNot(dest.0, value.0)),
                            Unary::IntCast | Unary::ToU64Bits => return None,
                        }
                    }
                    Op::Test { dest, source, variant } => {
                        let (SendRegClass::Scalar(Kind::Bool), SendRegClass::Ref(RefKind::OptionActorRef)) =
                            (classes[dest.0], classes[source.0])
                        else {
                            return None;
                        };
                        match variant {
                            SumVariant::Some => steps.push(SendStep::TestSome(dest.0, source.0)),
                            SumVariant::None => steps.push(SendStep::TestNone(dest.0, source.0)),
                            _ => return None,
                        }
                    }
                    Op::Extract { dest, source, variant: SumVariant::Some } => {
                        let (SendRegClass::Ref(RefKind::ActorRef), SendRegClass::Ref(RefKind::OptionActorRef)) =
                            (classes[dest.0], classes[source.0])
                        else {
                            return None;
                        };
                        steps.push(SendStep::ExtractSome(dest.0, source.0));
                    }
                    Op::Phi { dest, sources } => {
                        let pairs: Box<[(usize, usize)]> =
                            sources.iter().map(|(blk, reg)| (blk.0, reg.0)).collect();
                        match classes[dest.0] {
                            SendRegClass::Scalar(_) => steps.push(SendStep::Phi(dest.0, pairs)),
                            SendRegClass::Ref(_) => steps.push(SendStep::PhiRef(dest.0, pairs)),
                            SendRegClass::ReturnRecord => return None,
                        }
                    }
                    Op::CallUnit { name, args } if celc_async_mir::owned::is_direct_send(name) => {
                        if args.len() < 2 || args.len() > 5 {
                            return None;
                        }
                        if !matches!(classes[args[0].0], SendRegClass::Ref(RefKind::ActorRef)) {
                            return None;
                        }
                        let payload = &args[1..];
                        let mut arg_regs = [0usize; 4];
                        let mut arg_meta = payload.len() as u32;
                        for (k, r) in payload.iter().enumerate() {
                            let SendRegClass::Scalar(kind) = classes[r.0] else {
                                return None;
                            };
                            arg_regs[k] = r.0;
                            arg_meta |= kind_inline_tag(kind) << (4 + k * 2);
                        }
                        saw_any_send = true;
                        steps.push(SendStep::DirectSend {
                            callee: name.as_str().into(),
                            target: args[0].0,
                            arg_regs,
                            arg_meta,
                            arg_len: payload.len() as u8,
                        });
                    }
                    _ => return None,
                }
            }
            let exit = match &b.exit {
                Some(Exit::Jump(t)) => SendExit::Jump(t.0),
                Some(Exit::Branch { condition, yes, no }) => {
                    if !matches!(classes[condition.0], SendRegClass::Scalar(Kind::Bool)) {
                        return None;
                    }
                    SendExit::Branch {
                        cond: condition.0,
                        yes: yes.0,
                        no: no.0,
                    }
                }
                Some(Exit::Return(ret_reg)) => {
                    let fields = ret_records.get(&ret_reg.0)?;
                    if fields.len() != state_len {
                        return None;
                    }
                    let mut out_scalars = Vec::new();
                    for (i, slot) in state_slots.iter().enumerate() {
                        let out_reg = fields[i].0;
                        match *slot {
                            SendStateSlot::Scalar(kind, _) => {
                                if !matches!(classes[out_reg], SendRegClass::Scalar(_)) {
                                    return None;
                                }
                                out_scalars.push((i, kind, out_reg));
                            }
                            SendStateSlot::Ref(_, _) => {
                                if ref_origin[out_reg] != Some(i) {
                                    return None;
                                }
                            }
                        }
                    }
                    SendExit::Return(out_scalars.into_boxed_slice())
                }
                Some(Exit::Trap) => SendExit::Trap,
                _ => return None,
            };
            compiled_blocks.push(SendBlock {
                steps: steps.into_boxed_slice(),
                exit,
            });
        }
        if !saw_any_send {
            return None;
        }
        Some(Self {
            state_slots: state_slots.into_boxed_slice(),
            arg_regs: arg_regs.into_boxed_slice(),
            blocks: compiled_blocks.into_boxed_slice(),
            min_fuel: (total_ops as u64) + 2,
        })
    }

    #[inline]
    pub(super) fn run_u64_batch(
        &self,
        hot: &mut HotState,
        first: u64,
        budget: u32,
        max_batch: u32,
        options: &owned_async::Options,
        send_host: &dyn owned_async::DirectSendHost,
        mut next_u64: impl FnMut() -> Option<u64>,
    ) -> Result<(u32, crate::eval::Stats, Option<u64>), u64> {
        if self.arg_regs.len() != 1
            || self.arg_regs[0].kind != Kind::Unsigned
            || options.cancel.is_some()
            || options.deadline.is_some()
            || options.shared.is_some()
            || u64::from(budget) < self.min_fuel
            || hot.values.len() != self.state_slots.len()
        {
            return Err(first);
        }
        let max_batch = max_batch.max(1);
        let state_len = self.state_slots.len();
        if state_len > MAX_SEND_REGS {
            return Err(first);
        }
        let mut state_vals = [0u64; MAX_SEND_REGS];
        let mut state_refs = [None::<(u64, u64)>; MAX_SEND_REGS];
        for (i, slot) in self.state_slots.iter().enumerate() {
            match *slot {
                SendStateSlot::Scalar(kind, _) => {
                    let Some(bits) = kind.bits(&hot.values[i]) else {
                        return Err(first);
                    };
                    state_vals[i] = bits;
                }
                SendStateSlot::Ref(rk, _) => {
                    let Some(r) = load_ref_state(rk, &hot.values[i]) else {
                        return Err(first);
                    };
                    state_refs[i] = r;
                }
            }
        }

        let arg_reg = self.arg_regs[0].index;
        let mut regs = [0u64; MAX_SEND_REGS];
        let mut refs = [None::<(u64, u64)>; MAX_SEND_REGS];
        let mut processed = 0u32;
        let mut total_fuel = 0u64;
        let mut any_modified = false;
        let mut cur_arg = first;
        let mut leftover = None;

        'batch: loop {
            for (i, slot) in self.state_slots.iter().enumerate() {
                match *slot {
                    SendStateSlot::Scalar(_, reg) => regs[reg] = state_vals[i],
                    SendStateSlot::Ref(_, reg) => refs[reg] = state_refs[i],
                }
            }
            regs[arg_reg] = cur_arg;

            let mut block = 0usize;
            let mut prev = usize::MAX;
            let mut fuel = 1u64;
            let rem_budget = u64::from(budget).saturating_sub(total_fuel);

            let out_scalars = loop {
                let b = &self.blocks[block];
                for step in &b.steps {
                    fuel += 1;
                    let ok = match step {
                        SendStep::Const(d, v) => {
                            regs[*d] = *v;
                            true
                        }
                        SendStep::Copy(d, s) => {
                            regs[*d] = regs[*s];
                            true
                        }
                        SendStep::CopyRef(d, s) => {
                            refs[*d] = refs[*s];
                            true
                        }
                        SendStep::Add(d, l, r) => match regs[*l].checked_add(regs[*r]) {
                            Some(v) => {
                                regs[*d] = v;
                                true
                            }
                            None => false,
                        },
                        SendStep::Sub(d, l, r) => match regs[*l].checked_sub(regs[*r]) {
                            Some(v) => {
                                regs[*d] = v;
                                true
                            }
                            None => false,
                        },
                        SendStep::Binary(d, kind, op, l, r) => {
                            let (a, b) = (regs[*l], regs[*r]);
                            let res = match *kind {
                                Kind::Signed => crate::checked_integer_binary!(*op, a as i64, b as i64, |n| n as u64, u64::from),
                                Kind::Unsigned => crate::checked_integer_binary!(*op, a, b, |n| n, u64::from),
                                Kind::Bool if *op == Binary::NotEqual => Some(u64::from(a != b)),
                                Kind::Bool => None,
                            };
                            match res {
                                Some(v) => {
                                    regs[*d] = v;
                                    true
                                }
                                None => false,
                            }
                        }
                        SendStep::Equal(d, l, r) => {
                            regs[*d] = u64::from(regs[*l] == regs[*r]);
                            true
                        }
                        SendStep::Neg(d, v) => match (regs[*v] as i64).checked_neg() {
                            Some(v) => {
                                regs[*d] = v as u64;
                                true
                            }
                            None => false,
                        },
                        SendStep::Not(d, v) => {
                            regs[*d] = u64::from(regs[*v] == 0);
                            true
                        }
                        SendStep::BitNot(d, v) => {
                            regs[*d] = !regs[*v];
                            true
                        }
                        SendStep::TestSome(d, s) => {
                            regs[*d] = u64::from(refs[*s].is_some());
                            true
                        }
                        SendStep::TestNone(d, s) => {
                            regs[*d] = u64::from(refs[*s].is_none());
                            true
                        }
                        SendStep::ExtractSome(d, s) => match refs[*s] {
                            Some(r) => {
                                refs[*d] = Some(r);
                                true
                            }
                            None => false,
                        },
                        SendStep::Phi(d, sources) => match sources.iter().find(|(blk, _)| *blk == prev) {
                            Some((_, src)) => {
                                regs[*d] = regs[*src];
                                true
                            }
                            None => false,
                        },
                        SendStep::PhiRef(d, sources) => match sources.iter().find(|(blk, _)| *blk == prev) {
                            Some((_, src)) => {
                                refs[*d] = refs[*src];
                                true
                            }
                            None => false,
                        },
                        SendStep::DirectSend { callee, target, arg_regs, arg_meta, arg_len } => {
                            if let Some((domain, slot)) = refs[*target] {
                                let mut values = [0u64; 4];
                                let n = usize::from(*arg_len);
                                for k in 0..n {
                                    values[k] = regs[arg_regs[k]];
                                }
                                let scalars = owned_async::InlineScalars {
                                    meta: *arg_meta,
                                    values,
                                };
                                match send_host.send_inline_scalars(callee, domain, slot, scalars, options) {
                                    Ok(true) => true,
                                    Ok(false) => send_host
                                        .send_inline(callee, domain, slot, scalars.into_direct_args(), options)
                                        .is_ok(),
                                    Err(_) => false,
                                }
                            } else {
                                false
                            }
                        }
                    };
                    if !ok {
                        if processed == 0 {
                            return Err(cur_arg);
                        }
                        leftover = Some(cur_arg);
                        break 'batch;
                    }
                }
                if fuel > rem_budget {
                    if processed == 0 {
                        return Err(cur_arg);
                    }
                    leftover = Some(cur_arg);
                    break 'batch;
                }
                match &b.exit {
                    SendExit::Jump(t) => {
                        prev = block;
                        block = *t;
                    }
                    SendExit::Branch { cond, yes, no } => {
                        prev = block;
                        block = if regs[*cond] != 0 { *yes } else { *no };
                    }
                    SendExit::Trap => {
                        if processed == 0 {
                            return Err(cur_arg);
                        }
                        leftover = Some(cur_arg);
                        break 'batch;
                    }
                    SendExit::Return(out_scalars) => break out_scalars,
                }
            };

            for &(field_idx, _kind, out_reg) in out_scalars.iter() {
                let new_bits = regs[out_reg];
                if state_vals[field_idx] != new_bits {
                    state_vals[field_idx] = new_bits;
                    any_modified = true;
                }
            }
            processed += 1;
            total_fuel = total_fuel.saturating_add(fuel);
            if processed >= max_batch || total_fuel.saturating_add(self.min_fuel) > u64::from(budget) {
                break;
            }
            let Some(nxt) = next_u64() else {
                break;
            };
            cur_arg = nxt;
        }

        if any_modified {
            for (i, slot) in self.state_slots.iter().enumerate() {
                if let SendStateSlot::Scalar(kind, _) = *slot {
                    let bits = state_vals[i];
                    if kind.bits(&hot.values[i]) != Some(bits) {
                        hot.values[i] = kind.value(bits);
                    }
                }
            }
            hot.state_modified = true;
        }
        hot.dirty = true;
        Ok((
            processed,
            crate::eval::Stats {
                fuel_used: total_fuel,
                max_depth: 1,
                backend: "actor-send-leaf",
                ..Default::default()
            },
            leftover,
        ))
    }

    #[inline]
    pub(super) fn run_u64(
        &self,
        hot: &mut HotState,
        arg: u64,
        budget: u32,
        options: &owned_async::Options,
        send_host: &dyn owned_async::DirectSendHost,
    ) -> Option<crate::eval::Stats> {
        if self.arg_regs.len() != 1
            || self.arg_regs[0].kind != Kind::Unsigned
            || options.cancel.is_some()
            || options.deadline.is_some()
            || options.shared.is_some()
            || u64::from(budget) < self.min_fuel
        {
            return None;
        }
        let mut regs = [0u64; MAX_SEND_REGS];
        regs[self.arg_regs[0].index] = arg;
        self.exec(hot, &mut regs, budget, options, send_host)
    }

    #[inline]
    pub(super) fn run_scalars(
        &self,
        hot: &mut HotState,
        scalars: owned_async::InlineScalars,
        budget: u32,
        options: &owned_async::Options,
        send_host: &dyn owned_async::DirectSendHost,
    ) -> Option<crate::eval::Stats> {
        if scalars.is_record()
            || scalars.len() != self.arg_regs.len()
            || options.cancel.is_some()
            || options.deadline.is_some()
            || options.shared.is_some()
            || u64::from(budget) < self.min_fuel
        {
            return None;
        }
        let mut regs = [0u64; MAX_SEND_REGS];
        for (i, reg) in self.arg_regs.iter().enumerate() {
            if !reg.kind.matches_tag(scalars.tag_at(i)) {
                return None;
            }
            regs[reg.index] = scalars.values[i];
        }
        self.exec(hot, &mut regs, budget, options, send_host)
    }

    #[inline]
    fn exec(
        &self,
        hot: &mut HotState,
        regs: &mut [u64; MAX_SEND_REGS],
        budget: u32,
        options: &owned_async::Options,
        send_host: &dyn owned_async::DirectSendHost,
    ) -> Option<crate::eval::Stats> {
        if hot.values.len() != self.state_slots.len() {
            return None;
        }
        let mut refs = [None::<(u64, u64)>; MAX_SEND_REGS];
        for (i, slot) in self.state_slots.iter().enumerate() {
            match *slot {
                SendStateSlot::Scalar(kind, reg) => {
                    regs[reg] = kind.bits(&hot.values[i])?;
                }
                SendStateSlot::Ref(rk, reg) => {
                    refs[reg] = load_ref_state(rk, &hot.values[i])?;
                }
            }
        }
        let mut block = 0usize;
        let mut prev = usize::MAX;
        let mut fuel = 1u64;
        loop {
            let b = &self.blocks[block];
            for step in &b.steps {
                fuel += 1;
                match step {
                    SendStep::Const(d, v) => regs[*d] = *v,
                    SendStep::Copy(d, s) => regs[*d] = regs[*s],
                    SendStep::CopyRef(d, s) => refs[*d] = refs[*s],
                    SendStep::Add(d, l, r) => regs[*d] = regs[*l].checked_add(regs[*r])?,
                    SendStep::Sub(d, l, r) => regs[*d] = regs[*l].checked_sub(regs[*r])?,
                    SendStep::Binary(d, kind, op, l, r) => {
                        let (a, b) = (regs[*l], regs[*r]);
                        regs[*d] = match *kind {
                            Kind::Signed => crate::checked_integer_binary!(*op, a as i64, b as i64, |n| n as u64, u64::from)?,
                            Kind::Unsigned => crate::checked_integer_binary!(*op, a, b, |n| n, u64::from)?,
                            Kind::Bool if *op == Binary::NotEqual => u64::from(a != b),
                            Kind::Bool => return None,
                        };
                    }
                    SendStep::Equal(d, l, r) => regs[*d] = u64::from(regs[*l] == regs[*r]),
                    SendStep::Neg(d, v) => regs[*d] = (regs[*v] as i64).checked_neg()? as u64,
                    SendStep::Not(d, v) => regs[*d] = u64::from(regs[*v] == 0),
                    SendStep::BitNot(d, v) => regs[*d] = !regs[*v],
                    SendStep::TestSome(d, s) => regs[*d] = u64::from(refs[*s].is_some()),
                    SendStep::TestNone(d, s) => regs[*d] = u64::from(refs[*s].is_none()),
                    SendStep::ExtractSome(d, s) => {
                        let r = refs[*s]?;
                        refs[*d] = Some(r);
                    }
                    SendStep::Phi(d, sources) => {
                        let (_, src) = sources.iter().find(|(blk, _)| *blk == prev)?;
                        regs[*d] = regs[*src];
                    }
                    SendStep::PhiRef(d, sources) => {
                        let (_, src) = sources.iter().find(|(blk, _)| *blk == prev)?;
                        refs[*d] = refs[*src];
                    }
                    SendStep::DirectSend { callee, target, arg_regs, arg_meta, arg_len } => {
                        let (domain, slot) = refs[*target]?;
                        let mut values = [0u64; 4];
                        let n = usize::from(*arg_len);
                        for k in 0..n {
                            values[k] = regs[arg_regs[k]];
                        }
                        let scalars = owned_async::InlineScalars {
                            meta: *arg_meta,
                            values,
                        };
                        match send_host.send_inline_scalars(callee, domain, slot, scalars, options) {
                            Ok(true) => {}
                            Ok(false) => {
                                send_host
                                    .send_inline(callee, domain, slot, scalars.into_direct_args(), options)
                                    .ok()?;
                            }
                            Err(_) => return None,
                        }
                    }
                }
            }
            if fuel > u64::from(budget) {
                // Only safe to bail if we didn't send, which is guaranteed by budget >= MAX_SEND_OPS
                // check below; if budget was tiny, bail before send above.
                return None;
            }
            match &b.exit {
                SendExit::Jump(t) => {
                    prev = block;
                    block = *t;
                }
                SendExit::Branch { cond, yes, no } => {
                    prev = block;
                    block = if regs[*cond] != 0 { *yes } else { *no };
                }
                SendExit::Trap => return None,
                SendExit::Return(out_scalars) => {
                    let mut modified = false;
                    for &(field_idx, kind, out_reg) in out_scalars.iter() {
                        let new_bits = regs[out_reg];
                        if kind.bits(&hot.values[field_idx]) != Some(new_bits) {
                            hot.values[field_idx] = kind.value(new_bits);
                            modified = true;
                        }
                    }
                    hot.dirty = true;
                    if modified {
                        hot.state_modified = true;
                    }
                    return Some(crate::eval::Stats {
                        fuel_used: fuel,
                        max_depth: 1,
                        backend: "actor-send-leaf",
                        ..Default::default()
                    });
                }
            }
        }
    }
}

#[cfg(test)]
mod direct_send_leaf_tests {
    use super::*;

    #[test]
    fn direct_send_leaf_matches_ring_and_mesh_handlers() {
        let src = r#"
actor RingLatch {
    state { done: u64 = 0 }
    Mark(v: u64) -> state.done = 1 .
}
actor RingNode {
    state {
        next: Option<ActorRef<RingNode>> = None,
        latch: Option<ActorRef<RingLatch>> = None
    }
    Token(hops: u64) ->
        if hops == 0 -> begin
            case state.latch of
                Some(l) -> begin send(l, RingLatch::Mark(0)) end;
                None -> begin end
            end
        end; _ -> begin
            case state.next of
                Some(n) -> begin send(n, RingNode::Token(hops - 1)) end;
                None -> begin end
            end
        end end
    .
}
actor MeshLatch {
    state { sum: u64 = 0 }
    Done(v: u64) -> state.sum += v .
}
actor MeshNode {
    state {
        sum: u64 = 0,
        count: u64 = 0,
        expected: u64 = 0,
        latch: Option<ActorRef<MeshLatch>> = None
    }
    Msg(v: u64) ->
        state.sum += v,
        state.count += 1,
        if state.count == state.expected -> begin
            case state.latch of
                Some(l) -> begin send(l, MeshLatch::Done(state.sum)) end;
                None -> begin end
            end
        end end
    .
}
"#;
        let program = celc_parser::parse(src).expect("parse");
        let prepared = celc_actor::local_actor::prepare(&program).expect("prepare");
        let image = Arc::new(CodeImage::new(1, [1; 32], 1, ()));
        let catalog = crate::local_actor::Catalog::compile(&prepared, image).expect("compile catalog");
        let ring_plan = &catalog.plans()["RingNode"];
        let token_id = ring_plan.contract().handlers.iter().find(|h| h.name == "Token").unwrap().id;
        if ring_plan.send_leaf(token_id).is_none() {
            let exe = ring_plan.handlers.get(&token_id).unwrap();
            let segs = exe.program().entry().segments();
            panic!("RingNode::Token did NOT match DirectSendLeaf! segs={} kinds={:?} blocks={:?}", segs.len(), segs[0].function.kinds, segs[0].function.blocks);
        }
        let mesh_plan = &catalog.plans()["MeshNode"];
        let msg_id = mesh_plan.contract().handlers.iter().find(|h| h.name == "Msg").unwrap().id;
        if mesh_plan.send_leaf(msg_id).is_none() {
            let exe = mesh_plan.handlers.get(&msg_id).unwrap();
            let segs = exe.program().entry().segments();
            panic!("MeshNode::Msg did NOT match DirectSendLeaf! segs={} kinds={:?} blocks={:?}", segs.len(), segs[0].function.kinds, segs[0].function.blocks);
        }
    }
}
