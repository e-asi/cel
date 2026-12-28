//! Typed MIR borrow/move & region shadow checker (`AUD-02` / `EX-06`).
//!
//! Performs:
//! 1. Forward CFG may-moved worklist dataflow over verified `nested::Function`
//!    SSA graphs using exact `ValueShape` Copy/Move classification.
//! 2. NLL-style backward liveness region analysis for borrow-shaped registers
//!    (detecting move-while-borrowed, mutate-while-borrowed, and escaping local
//!    borrows; zero-cost fast-path when no borrow-shaped registers are present).
//! 3. Non-blocking shadow auditing controlled by `CEL_BORROW_SHADOW`
//!    (`1`/`true`/`on` for diagnostic summary, `verbose`/`2` for full stats,
//!    unset/`0`/`false`/`off` for zero-overhead bypass).

use std::collections::{HashMap, VecDeque};
use std::sync::OnceLock;

use crate::codecs;
use crate::nested::{
    defined_register_iter, Block, Exit, Function, Op, Reg, SourceLoc, CODE_APPLY, STACKTRACE,
};
use crate::sum_layout::ValueShape;

/// Category of ownership/borrow violation detected on Typed MIR or async
/// segment boundaries.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum BorrowDiagnosticKind {
    /// A non-Copy register was read after it may have been moved.
    UseAfterMove,
    /// A non-Copy register was moved a second time without redefinition.
    DoubleMove,
    /// An owned register was moved while a live borrow still references it.
    MoveWhileBorrowed,
    /// An owned container/record was mutated while a live borrow references it.
    MutateWhileBorrowed,
    /// A borrow derived from a local register escapes the function on return.
    EscapingBorrow,
    /// A borrow-shaped value is passed as an argument into an `await` call.
    BorrowIntoAwait,
    /// A borrow-shaped value is carried across an `await` suspension boundary.
    BorrowAcrossSuspend,
}

/// One shadow-checker finding with MIR coordinates and optional source location.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BorrowDiagnostic {
    pub function: String,
    pub kind: BorrowDiagnosticKind,
    pub reg: Reg,
    pub block: Block,
    pub op: Option<usize>,
    pub location: Option<SourceLoc>,
    pub message: String,
}

/// Summary across a batch of checked Typed MIR functions.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ShadowReport {
    pub functions_checked: usize,
    pub non_copy_registers: usize,
    pub borrow_registers: usize,
    pub diagnostics: Vec<BorrowDiagnostic>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ShadowMode {
    Off,
    Summary,
    Verbose,
}

fn shadow_mode() -> ShadowMode {
    static MODE: OnceLock<ShadowMode> = OnceLock::new();
    *MODE.get_or_init(|| {
        let Ok(raw) = std::env::var("CEL_BORROW_SHADOW") else {
            return ShadowMode::Off;
        };
        match raw.trim().to_ascii_lowercase().as_str() {
            "" | "0" | "false" | "off" | "no" => ShadowMode::Off,
            "2" | "verbose" | "debug" | "all" => ShadowMode::Verbose,
            _ => ShadowMode::Summary,
        }
    })
}

/// Fast, cached check for whether shadow borrow checking is enabled via
/// `CEL_BORROW_SHADOW`. Returns `false` in one branch with zero allocation
/// when disabled.
#[inline]
pub fn shadow_enabled() -> bool {
    shadow_mode() != ShadowMode::Off
}

/// Non-blocking shadow audit hook for compilation/check pipelines.
/// Immediately returns with zero allocation when `CEL_BORROW_SHADOW` is off.
#[inline]
pub fn shadow_audit(stage: &str, functions: &[Function]) {
    let mode = shadow_mode();
    if mode == ShadowMode::Off || functions.is_empty() {
        return;
    }
    let report = check_functions(functions);
    emit_shadow_report(stage, &report, mode);
}

/// Emit a precomputed `ShadowReport` according to `CEL_BORROW_SHADOW`.
pub fn emit_shadow_report_if_enabled(stage: &str, report: &ShadowReport) {
    let mode = shadow_mode();
    if mode == ShadowMode::Off {
        return;
    }
    emit_shadow_report(stage, report, mode);
}

fn emit_shadow_report(stage: &str, report: &ShadowReport, mode: ShadowMode) {
    if mode == ShadowMode::Verbose || !report.diagnostics.is_empty() {
        eprintln!(
            "[borrow-shadow:{stage}] functions={} non_copy_regs={} borrow_regs={} diagnostics={}",
            report.functions_checked,
            report.non_copy_registers,
            report.borrow_registers,
            report.diagnostics.len()
        );
        for diag in report.diagnostics.iter().take(16) {
            eprintln!("  [{:?}] {}", diag.kind, diag.message);
        }
        if report.diagnostics.len() > 16 {
            eprintln!("  ... ({} more)", report.diagnostics.len() - 16);
        }
    }
}

/// Returns `true` if `shape` is or recursively contains a borrowed reference
/// representation (`&T` carrier).
pub fn is_borrow_shape(shape: &ValueShape) -> bool {
    match shape {
        ValueShape::Struct { name, fields } => {
            name.starts_with('&') || fields.iter().any(|(_, field)| is_borrow_shape(field))
        }
        ValueShape::Option(child)
        | ValueShape::Array(child, _)
        | ValueShape::Slice(child)
        | ValueShape::Vector(child) => is_borrow_shape(child),
        ValueShape::Result(ok, err) => is_borrow_shape(ok) || is_borrow_shape(err),
        ValueShape::Map(entry) => is_borrow_shape(entry),
        ValueShape::Enum { variants, .. } => variants
            .iter()
            .any(|(_, payload)| payload.as_ref().is_some_and(is_borrow_shape)),
        ValueShape::I64
        | ValueShape::U64
        | ValueShape::Narrow(_)
        | ValueShape::Wide(_)
        | ValueShape::Float(_)
        | ValueShape::Bool
        | ValueShape::Char
        | ValueShape::Atom
        | ValueShape::Text
        | ValueShape::HeapText
        | ValueShape::Binary => false,
    }
}

/// Language-level Copy classification for Typed MIR `ValueShape`.
///
/// Matches cel's ownership semantics: scalars and `atom` are Copy even when
/// `atom` is heap-interned in the VM; owned heap containers (`HeapText`,
/// `Vector`, `Map`, `Binary`) and aggregates containing them are Move types.
/// Shared borrows (`is_borrow_shape`) are Copy handles tracked separately by
/// region liveness.
pub fn is_copy_shape(shape: &ValueShape) -> bool {
    if is_borrow_shape(shape) {
        return true;
    }
    match shape {
        ValueShape::I64
        | ValueShape::U64
        | ValueShape::Narrow(_)
        | ValueShape::Wide(_)
        | ValueShape::Float(_)
        | ValueShape::Bool
        | ValueShape::Char
        | ValueShape::Atom => true,
        ValueShape::Text
        | ValueShape::HeapText
        | ValueShape::Vector(_)
        | ValueShape::Map(_)
        | ValueShape::Binary => false,
        ValueShape::Option(child) | ValueShape::Array(child, _) | ValueShape::Slice(child) => {
            is_copy_shape(child)
        }
        ValueShape::Result(ok, err) => is_copy_shape(ok) && is_copy_shape(err),
        ValueShape::Struct { name, fields } => {
            !name.starts_with(crate::owned_boundary::CARRIER_PREFIX)
                && fields.iter().all(|(_, field)| is_copy_shape(field))
        }
        ValueShape::Enum { variants, .. } => variants
            .iter()
            .all(|(_, payload)| payload.as_ref().is_none_or(is_copy_shape)),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Access {
    Read,
    Move,
    /// Receiver mutation of an owned container/record (also consumes old SSA
    /// register to produce the updated register).
    Mutate,
}

impl Access {
    #[inline]
    fn consumes(self) -> bool {
        matches!(self, Access::Move | Access::Mutate)
    }
}

/// Compact fixed-size bitset for tracking register sets.
#[derive(Clone, PartialEq, Eq)]
struct RegBitSet {
    words: Vec<u64>,
}

impl RegBitSet {
    fn new(len: usize) -> Self {
        Self {
            words: vec![0; len.div_ceil(64)],
        }
    }

    #[inline]
    fn get(&self, reg: Reg) -> bool {
        let word = reg.0 / 64;
        let bit = reg.0 % 64;
        self.words
            .get(word)
            .is_some_and(|w| (w & (1u64 << bit)) != 0)
    }

    #[inline]
    fn set(&mut self, reg: Reg) {
        let word = reg.0 / 64;
        let bit = reg.0 % 64;
        if let Some(w) = self.words.get_mut(word) {
            *w |= 1u64 << bit;
        }
    }

    #[inline]
    fn clear(&mut self, reg: Reg) {
        let word = reg.0 / 64;
        let bit = reg.0 % 64;
        if let Some(w) = self.words.get_mut(word) {
            *w &= !(1u64 << bit);
        }
    }

    fn union_with(&mut self, other: &Self) -> bool {
        let mut changed = false;
        for (dst, src) in self.words.iter_mut().zip(&other.words) {
            let next = *dst | *src;
            if next != *dst {
                *dst = next;
                changed = true;
            }
        }
        changed
    }

    fn iter_ones(&self) -> impl Iterator<Item = Reg> + '_ {
        self.words.iter().enumerate().flat_map(|(w_idx, &word)| {
            let mut bits = word;
            std::iter::from_fn(move || {
                if bits == 0 {
                    return None;
                }
                let tz = bits.trailing_zeros() as usize;
                bits &= bits - 1;
                Some(Reg(w_idx * 64 + tz))
            })
        })
    }
}

fn is_readonly_callee(name: &str) -> bool {
    codecs::is_builtin(name)
        || celc_parser::value_builtins::signature(name).is_some()
        || celc_parser::runtime_primitives::is_builtin(name)
        || matches!(
            name,
            "print"
                | "print_i64"
                | "print_u64"
                | "print_bool"
                | "assert"
                | "len"
                | "str_len"
                | "str_eq"
                | "str_concat"
                | "str_slice"
                | "str_clone"
                | "vec_clone"
                | "vec_capacity"
                | "vec_from"
                | "vec_get"
                | "vec_len"
                | "vec_is_empty"
                | "clone"
                | "map_get"
                | "map_has"
                | "map_at"
                | "map_is_empty"
                | "map_keys"
                | "map_values"
                | "map_entries"
                | "binary_concat"
                | "binary_slice"
                | "binary_len"
                | "binary_is_empty"
                | "binary_eq"
                | "str_contains"
                | "str_starts_with"
                | "str_ends_with"
                | "str_find"
                | "str_is_empty"
                | "to_string"
                | "__cel_format_values"
                | "__cel_list_pattern_case_bind"
                | "__cel_list_pattern_bind"
                | STACKTRACE
                | CODE_APPLY
                | celc_parser::list_patterns::MATCH_SUBJECT
                | celc_parser::list_patterns::VARIANT_PROBE
                | celc_parser::list_patterns::MATCH_UNWRAP
                | celc_parser::list_patterns::MATCH_SHAPE
                | celc_parser::list_patterns::MATCH_EQUAL
                | celc_parser::list_patterns::SCAN
                | celc_parser::list_patterns::SEQUENCE_INPUT
                | celc_parser::list_patterns::SEQUENCE_LEN
                | celc_parser::list_patterns::SEQUENCE_COVERAGE
                | celc_parser::list_patterns::SEQUENCE_ITEM
                | celc_parser::list_patterns::SEQUENCE_TAIL
                | celc_parser::list_patterns::MATCH_INDEXED_ITEM
                | celc_parser::list_patterns::MATCH_INDEXED_TAIL
        )
        || name.starts_with("__cel_proc_tcp_")
        || crate::const_table::is_const_table(name)
}

/// Visit every operand of `op` (excluding `Op::Phi`, which is handled on
/// predecessor edges) with its language-level `Access` mode.
fn visit_op_operands(
    op: &Op,
    kinds: &[ValueShape],
    callees: Option<&HashMap<&str, &[bool]>>,
    mut f: impl FnMut(Reg, Access),
) {
    match op {
        Op::Const { .. } | Op::MapNew { .. } | Op::BinaryNew { .. } | Op::Phi { .. } => {}
        Op::Len { source, .. }
        | Op::Capacity { source, .. }
        | Op::Clone { source, .. }
        | Op::VecClone { source, .. }
        | Op::TextClone { source, .. }
        | Op::VecFrom { source, .. }
        | Op::Field { source, .. }
        | Op::Test { source, .. }
        | Op::Extract { source, .. } => f(*source, Access::Read),
        Op::Unary { value, .. } => f(*value, Access::Read),
        Op::VecNew { capacity, .. } => f(*capacity, Access::Read),
        Op::Equal { left, right, .. }
        | Op::Binary { left, right, .. }
        | Op::TextConcat { left, right, .. }
        | Op::BinaryConcat { left, right, .. } => {
            f(*left, Access::Read);
            f(*right, Access::Read);
        }
        Op::TextQuery { source, needle, .. } => {
            f(*source, Access::Read);
            f(*needle, Access::Read);
        }
        Op::Index { source, index, .. } => {
            f(*source, Access::Read);
            f(*index, Access::Read);
        }
        Op::Slice {
            source, start, end, ..
        } => {
            f(*source, Access::Read);
            f(*start, Access::Read);
            f(*end, Access::Read);
        }
        Op::MapGet { source, key, .. } => {
            f(*source, Access::Read);
            f(*key, Access::Read);
        }
        // Container/record update operations mutate the receiver (consuming
        // its old SSA register to produce the updated register).
        Op::WithIndex {
            source,
            index,
            value,
            ..
        }
        | Op::VecInsert {
            source,
            index,
            value,
            ..
        } => {
            f(*source, Access::Mutate);
            f(*index, Access::Read);
            f(*value, Access::Move);
        }
        Op::WithField { source, value, .. }
        | Op::VecPush { source, value, .. }
        | Op::BinaryPush { source, value, .. } => {
            f(*source, Access::Mutate);
            f(*value, Access::Move);
        }
        Op::MapPut {
            source, key, value, ..
        } => {
            f(*source, Access::Mutate);
            f(*key, Access::Read);
            f(*value, Access::Move);
        }
        Op::MapRemove { source, key, .. } => {
            f(*source, Access::Mutate);
            f(*key, Access::Read);
        }
        Op::VecReserve {
            source, additional, ..
        } => {
            f(*source, Access::Mutate);
            f(*additional, Access::Read);
        }
        Op::VecClear { source, .. }
        | Op::VecReverse { source, .. }
        | Op::VecPop { source, .. } => {
            f(*source, Access::Mutate);
        }
        Op::VecExtend { source, other, .. } => {
            f(*source, Access::Mutate);
            f(*other, Access::Read);
        }
        Op::VecTruncate { source, length, .. } | Op::TextTruncate { source, length, .. } => {
            f(*source, Access::Mutate);
            f(*length, Access::Read);
        }
        Op::VecSwap {
            source,
            left,
            right,
            ..
        } => {
            f(*source, Access::Mutate);
            f(*left, Access::Read);
            f(*right, Access::Read);
        }
        Op::VecRemove { source, index, .. } => {
            f(*source, Access::Mutate);
            f(*index, Access::Read);
        }
        Op::TextSplice {
            source,
            start,
            end,
            replacement,
            ..
        } => {
            f(*source, Access::Mutate);
            f(*start, Access::Read);
            f(*end, Access::Read);
            f(*replacement, Access::Read);
        }
        Op::Array { elements, .. } => {
            for &elem in elements {
                f(elem, Access::Move);
            }
        }
        Op::Record { dest, fields } => {
            // Synthetic async boundary carrier records snapshot both await
            // arguments and in-scope locals; treat them as Read so they do not
            // falsely report a double-move of an argument that is still in scope.
            let is_carrier = matches!(
                kinds.get(dest.0),
                Some(ValueShape::Struct { name, .. })
                    if name.starts_with(crate::owned_boundary::CARRIER_PREFIX)
            );
            let mode = if is_carrier { Access::Read } else { Access::Move };
            for &elem in fields {
                f(elem, mode);
            }
        }
        Op::Make { payload, .. } => {
            if let Some(reg) = payload {
                f(*reg, Access::Move);
            }
        }
        Op::Call { name, args, .. } | Op::CallUnit { name, args } => {
            let all_ro = is_readonly_callee(name);
            let callee_bp = callees.and_then(|m| m.get(name.as_str())).copied();
            for (idx, &arg) in args.iter().enumerate() {
                let param_ro = callee_bp
                    .and_then(|bp| bp.get(idx).copied())
                    .unwrap_or(false);
                let mode = if all_ro || param_ro {
                    Access::Read
                } else {
                    Access::Move
                };
                f(arg, mode);
            }
        }
    }
}

/// Compute transitively live SSA registers so dead SSA merge Phis (emitted for
/// out-of-scope or already-moved locals at join blocks) do not spuriously
/// consume their incoming operands.
fn compute_live_regs(function: &Function, callees: Option<&HashMap<&str, &[bool]>>) -> RegBitSet {
    let mut live = RegBitSet::new(function.kinds.len());
    let mut phis: Vec<(Reg, &[(Block, Reg)])> = Vec::new();
    for block in &function.blocks {
        for op in &block.operations {
            if let Op::Phi { dest, sources } = op {
                phis.push((*dest, sources.as_slice()));
                continue;
            }
            visit_op_operands(op, &function.kinds, callees, |reg, _| live.set(reg));
        }
        if let Some(exit) = &block.exit {
            match exit {
                Exit::Return(reg) | Exit::Branch { condition: reg, .. } => live.set(*reg),
                Exit::ReturnCaptured { reply, values } => {
                    if let Some(reg) = reply {
                        live.set(*reg);
                    }
                    for reg in values {
                        live.set(*reg);
                    }
                }
                Exit::Jump(_) | Exit::ReturnUnit | Exit::Trap => {}
            }
        }
    }
    let mut changed = true;
    while changed {
        changed = false;
        for &(dest, sources) in &phis {
            if !live.get(dest) {
                continue;
            }
            for &(_, src) in sources {
                if !live.get(src) {
                    live.set(src);
                    changed = true;
                }
            }
        }
    }
    live
}

/// NLL-style backward liveness analysis for borrow-shaped registers.
/// Only invoked when `function` contains at least one borrow-shaped register.
fn compute_borrow_liveness(
    function: &Function,
    is_borrow: &[bool],
    callees: Option<&HashMap<&str, &[bool]>>,
) -> (Vec<RegBitSet>, Vec<RegBitSet>) {
    let num_blocks = function.blocks.len();
    let num_regs = function.kinds.len();
    let mut live_in: Vec<RegBitSet> = (0..num_blocks).map(|_| RegBitSet::new(num_regs)).collect();
    let mut live_out: Vec<RegBitSet> = (0..num_blocks).map(|_| RegBitSet::new(num_regs)).collect();

    let mut changed = true;
    while changed {
        changed = false;
        for b in (0..num_blocks).rev() {
            let block = &function.blocks[b];
            let mut out = RegBitSet::new(num_regs);
            if let Some(exit) = &block.exit {
                for succ in exit_successors(exit).chain(block.fault_target) {
                    if succ.0 >= num_blocks {
                        continue;
                    }
                    let mut succ_in = live_in[succ.0].clone();
                    for op in &function.blocks[succ.0].operations {
                        let Op::Phi { dest, sources } = op else {
                            break;
                        };
                        succ_in.clear(*dest);
                        if is_borrow.get(dest.0).copied().unwrap_or(false)
                            && live_in[succ.0].get(*dest)
                        {
                            if let Some((_, src)) =
                                sources.iter().find(|(from, _)| *from == Block(b))
                            {
                                if is_borrow.get(src.0).copied().unwrap_or(false) {
                                    succ_in.set(*src);
                                }
                            }
                        }
                    }
                    out.union_with(&succ_in);
                }
            }
            live_out[b] = out.clone();

            let mut cur = out;
            if let Some(exit) = &block.exit {
                match exit {
                    Exit::Return(reg) | Exit::Branch { condition: reg, .. } => {
                        if is_borrow.get(reg.0).copied().unwrap_or(false) {
                            cur.set(*reg);
                        }
                    }
                    Exit::ReturnCaptured { reply, values } => {
                        for reg in reply.iter().chain(values) {
                            if is_borrow.get(reg.0).copied().unwrap_or(false) {
                                cur.set(*reg);
                            }
                        }
                    }
                    Exit::Jump(_) | Exit::ReturnUnit | Exit::Trap => {}
                }
            }
            for op in block.operations.iter().rev() {
                if let Op::Phi { dest, .. } = op {
                    // Phi definitions stay in live_in[b] for predecessor edges
                    // to inspect, and are cleared when propagating into preds.
                    let _ = dest;
                    continue;
                }
                for dest in defined_register_iter(op) {
                    cur.clear(dest);
                }
                visit_op_operands(op, &function.kinds, callees, |reg, _| {
                    if is_borrow.get(reg.0).copied().unwrap_or(false) {
                        cur.set(reg);
                    }
                });
            }
            if live_in[b].union_with(&cur) {
                changed = true;
            }
        }
    }

    (live_in, live_out)
}

/// Propagate borrowed root provenance for every borrow-shaped register.
fn compute_borrow_roots(
    function: &Function,
    is_owned: &[bool],
    is_borrow: &[bool],
    callees: Option<&HashMap<&str, &[bool]>>,
) -> Vec<RegBitSet> {
    let num_regs = function.kinds.len();
    let mut roots: Vec<RegBitSet> = (0..num_regs).map(|_| RegBitSet::new(num_regs)).collect();

    let mut changed = true;
    while changed {
        changed = false;
        for block in &function.blocks {
            for op in &block.operations {
                if let Op::Phi { dest, sources } = op {
                    if !is_borrow.get(dest.0).copied().unwrap_or(false) {
                        continue;
                    }
                    for &(_, src) in sources {
                        if is_borrow.get(src.0).copied().unwrap_or(false) {
                            let src_roots = roots[src.0].clone();
                            if roots[dest.0].union_with(&src_roots) {
                                changed = true;
                            }
                        } else if is_owned.get(src.0).copied().unwrap_or(false)
                            && !roots[dest.0].get(src)
                        {
                            roots[dest.0].set(src);
                            changed = true;
                        }
                    }
                    continue;
                }
                // Explicit Clone/VecClone/TextClone creates an independent owned value.
                if matches!(
                    op,
                    Op::Clone { .. } | Op::VecClone { .. } | Op::TextClone { .. }
                ) {
                    continue;
                }
                for dest in defined_register_iter(op) {
                    if !is_borrow.get(dest.0).copied().unwrap_or(false) {
                        continue;
                    }
                    visit_op_operands(op, &function.kinds, callees, |src, _| {
                        if is_borrow.get(src.0).copied().unwrap_or(false) {
                            let src_roots = roots[src.0].clone();
                            if roots[dest.0].union_with(&src_roots) {
                                changed = true;
                            }
                        } else if is_owned.get(src.0).copied().unwrap_or(false)
                            && !roots[dest.0].get(src)
                        {
                            roots[dest.0].set(src);
                            changed = true;
                        }
                    });
                }
            }
        }
    }

    roots
}

/// Check region borrow constraints (move/mutate while borrowed, escaping local
/// borrow) using exact NLL per-instruction borrow liveness.
fn check_borrow_regions(
    function: &Function,
    reachable: &[bool],
    is_owned: &[bool],
    is_borrow: &[bool],
    callees: Option<&HashMap<&str, &[bool]>>,
    diagnostics: &mut Vec<BorrowDiagnostic>,
) {
    let (_, live_out) = compute_borrow_liveness(function, is_borrow, callees);
    let roots = compute_borrow_roots(function, is_owned, is_borrow, callees);
    let mut is_param = RegBitSet::new(function.kinds.len());
    for &p in &function.parameters {
        is_param.set(p);
    }

    for (block_idx, block) in function.blocks.iter().enumerate() {
        if !reachable[block_idx] {
            continue;
        }
        // Check escaping borrows at function exits.
        if let Some(exit) = &block.exit {
            let returned: Vec<Reg> = match exit {
                Exit::Return(reg) => vec![*reg],
                Exit::ReturnCaptured { reply, values } => {
                    reply.iter().chain(values).copied().collect()
                }
                Exit::Jump(_) | Exit::Branch { .. } | Exit::ReturnUnit | Exit::Trap => Vec::new(),
            };
            for reg in returned {
                if !is_borrow.get(reg.0).copied().unwrap_or(false) {
                    continue;
                }
                if roots[reg.0].iter_ones().any(|root| !is_param.get(root)) {
                    diagnostics.push(BorrowDiagnostic {
                        function: function.name.clone(),
                        kind: BorrowDiagnosticKind::EscapingBorrow,
                        reg,
                        block: Block(block_idx),
                        op: None,
                        location: None,
                        message: format!(
                            "escaping local borrow r{} returned from {} (bb{})",
                            reg.0, function.name, block_idx
                        ),
                    });
                }
            }
        }

        // Compute exact live-after-op borrow sets in reverse linear order.
        let op_count = block.operations.len();
        let mut live_after = vec![RegBitSet::new(function.kinds.len()); op_count];
        let mut cur = live_out[block_idx].clone();
        if let Some(exit) = &block.exit {
            match exit {
                Exit::Return(reg) | Exit::Branch { condition: reg, .. } => {
                    if is_borrow.get(reg.0).copied().unwrap_or(false) {
                        cur.set(*reg);
                    }
                }
                Exit::ReturnCaptured { reply, values } => {
                    for reg in reply.iter().chain(values) {
                        if is_borrow.get(reg.0).copied().unwrap_or(false) {
                            cur.set(*reg);
                        }
                    }
                }
                Exit::Jump(_) | Exit::ReturnUnit | Exit::Trap => {}
            }
        }
        for op_idx in (0..op_count).rev() {
            live_after[op_idx] = cur.clone();
            let op = &block.operations[op_idx];
            if matches!(op, Op::Phi { .. }) {
                continue;
            }
            for dest in defined_register_iter(op) {
                cur.clear(dest);
            }
            visit_op_operands(op, &function.kinds, callees, |reg, _| {
                if is_borrow.get(reg.0).copied().unwrap_or(false) {
                    cur.set(reg);
                }
            });
        }

        // Forward check against live_after[op_idx] (NLL region precision:
        // a borrow whose last use was before or at op_idx is no longer live
        // after op_idx and does not block subsequent moves/mutations).
        for (op_idx, op) in block.operations.iter().enumerate() {
            if matches!(op, Op::Phi { .. }) {
                continue;
            }
            let live_borrows = &live_after[op_idx];
            visit_op_operands(op, &function.kinds, callees, |reg, access| {
                if !access.consumes() || !is_owned.get(reg.0).copied().unwrap_or(false) {
                    return;
                }
                let conflicting = live_borrows
                    .iter_ones()
                    .find(|&borrow_reg| roots[borrow_reg.0].get(reg));
                if let Some(borrow_reg) = conflicting {
                    let kind = match access {
                        Access::Mutate => BorrowDiagnosticKind::MutateWhileBorrowed,
                        Access::Move => BorrowDiagnosticKind::MoveWhileBorrowed,
                        Access::Read => unreachable!(),
                    };
                    diagnostics.push(BorrowDiagnostic {
                        function: function.name.clone(),
                        kind,
                        reg,
                        block: Block(block_idx),
                        op: Some(op_idx),
                        location: function.location(block_idx, op_idx),
                        message: format!(
                            "{} r{} while borrow r{} is live in {} (bb{}, op {})",
                            match kind {
                                BorrowDiagnosticKind::MutateWhileBorrowed => "mutated",
                                BorrowDiagnosticKind::MoveWhileBorrowed => "moved",
                                _ => "used",
                            },
                            reg.0,
                            borrow_reg.0,
                            function.name,
                            block_idx,
                            op_idx
                        ),
                    });
                }
            });
        }
    }
}

/// Analyze a single Typed MIR function in shadow mode and return all detected
/// move/borrow diagnostics. Never mutates or rejects the function.
pub fn check_function(function: &Function) -> Vec<BorrowDiagnostic> {
    check_function_with_callees(function, None)
}

/// Analyze a single Typed MIR function with an optional inter-procedural table of
/// callee `borrowed_params` bitmasks so read-only user/stdlib calls are treated as `Access::Read`.
pub fn check_function_with_callees(
    function: &Function,
    callees: Option<&HashMap<&str, &[bool]>>,
) -> Vec<BorrowDiagnostic> {
    if function.blocks.is_empty() || function.kinds.is_empty() {
        return Vec::new();
    }

    let is_borrow: Vec<bool> = function.kinds.iter().map(is_borrow_shape).collect();
    let is_owned: Vec<bool> = function.kinds.iter().map(|s| !is_copy_shape(s)).collect();
    let has_borrows = is_borrow.iter().any(|&b| b);
    let has_owned = is_owned.iter().any(|&o| o);
    if !has_owned && !has_borrows {
        return Vec::new();
    }

    let live_regs = compute_live_regs(function, callees);
    let num_blocks = function.blocks.len();
    let num_regs = function.kinds.len();
    let mut reachable = vec![false; num_blocks];
    let mut in_moved: Vec<RegBitSet> = (0..num_blocks).map(|_| RegBitSet::new(num_regs)).collect();
    let mut queue = VecDeque::new();
    let mut in_queue = vec![false; num_blocks];

    reachable[0] = true;
    queue.push_back(0usize);
    in_queue[0] = true;

    // Step 1: Forward fixed-point worklist for may-moved bitsets.
    while let Some(block_idx) = queue.pop_front() {
        in_queue[block_idx] = false;
        let block = &function.blocks[block_idx];
        let mut state = in_moved[block_idx].clone();

        for op in &block.operations {
            if let Op::Phi { dest, .. } = op {
                state.clear(*dest);
                continue;
            }
            visit_op_operands(op, &function.kinds, callees, |reg, access| {
                if access.consumes() && is_owned.get(reg.0).copied().unwrap_or(false) {
                    state.set(reg);
                }
            });
            for dest in defined_register_iter(op) {
                state.clear(dest);
            }
        }

        if let Some(ft) = block.fault_target {
            if ft.0 < num_blocks {
                let mut edge_state = state.clone();
                apply_phi_edge(
                    &function.blocks[ft.0],
                    Block(block_idx),
                    &is_owned,
                    &live_regs,
                    &mut edge_state,
                    None,
                );
                let first_visit = !reachable[ft.0];
                reachable[ft.0] = true;
                let changed = in_moved[ft.0].union_with(&edge_state);
                if (first_visit || changed) && !in_queue[ft.0] {
                    in_queue[ft.0] = true;
                    queue.push_back(ft.0);
                }
            }
        }
        if let Some(exit) = &block.exit {
            apply_exit_moves(exit, &is_owned, &mut state);
            for succ in exit_successors(exit) {
                if succ.0 >= num_blocks {
                    continue;
                }
                let mut edge_state = state.clone();
                apply_phi_edge(
                    &function.blocks[succ.0],
                    Block(block_idx),
                    &is_owned,
                    &live_regs,
                    &mut edge_state,
                    None,
                );
                let first_visit = !reachable[succ.0];
                reachable[succ.0] = true;
                let changed = in_moved[succ.0].union_with(&edge_state);
                if (first_visit || changed) && !in_queue[succ.0] {
                    in_queue[succ.0] = true;
                    queue.push_back(succ.0);
                }
            }
        }
    }

    // Step 2: Single diagnostic pass using the converged may-moved sets.
    let mut diagnostics = Vec::new();
    if has_owned {
        for (block_idx, block) in function.blocks.iter().enumerate() {
            if !reachable[block_idx] {
                continue;
            }
            let mut state = in_moved[block_idx].clone();
            for (op_idx, op) in block.operations.iter().enumerate() {
                if let Op::Phi { dest, .. } = op {
                    state.clear(*dest);
                    continue;
                }
                // Phase A: evaluate all Read operands in the pre-instruction state
                // before Move/Mutate operands consume receivers (e.g. vec_extend(v, v)).
                visit_op_operands(op, &function.kinds, callees, |reg, access| {
                    if access != Access::Read || !is_owned.get(reg.0).copied().unwrap_or(false) {
                        return;
                    }
                    if state.get(reg) {
                        diagnostics.push(BorrowDiagnostic {
                            function: function.name.clone(),
                            kind: BorrowDiagnosticKind::UseAfterMove,
                            reg,
                            block: Block(block_idx),
                            op: Some(op_idx),
                            location: function.location(block_idx, op_idx),
                            message: format!(
                                "use after move of r{} in {} (bb{}, op {})",
                                reg.0, function.name, block_idx, op_idx
                            ),
                        });
                    }
                });
                // Phase B: check and apply Move/Mutate operands sequentially so
                // duplicate moves in the same op (e.g. f(x, x)) are still caught.
                visit_op_operands(op, &function.kinds, callees, |reg, access| {
                    if !access.consumes() || !is_owned.get(reg.0).copied().unwrap_or(false) {
                        return;
                    }
                    if state.get(reg) {
                        diagnostics.push(BorrowDiagnostic {
                            function: function.name.clone(),
                            kind: BorrowDiagnosticKind::DoubleMove,
                            reg,
                            block: Block(block_idx),
                            op: Some(op_idx),
                            location: function.location(block_idx, op_idx),
                            message: format!(
                                "double move of r{} in {} (bb{}, op {})",
                                reg.0, function.name, block_idx, op_idx
                            ),
                        });
                    }
                    state.set(reg);
                });
                for dest in defined_register_iter(op) {
                    state.clear(dest);
                }
            }

            if let Some(ft) = block.fault_target {
                if ft.0 < num_blocks {
                    let mut edge_state = state.clone();
                    apply_phi_edge(
                        &function.blocks[ft.0],
                        Block(block_idx),
                        &is_owned,
                        &live_regs,
                        &mut edge_state,
                        Some((function, ft, &mut diagnostics)),
                    );
                }
            }
            if let Some(exit) = &block.exit {
                check_and_apply_exit(
                    function,
                    Block(block_idx),
                    exit,
                    &is_owned,
                    &mut state,
                    &mut diagnostics,
                );
                for succ in exit_successors(exit) {
                    if succ.0 >= num_blocks {
                        continue;
                    }
                    let mut edge_state = state.clone();
                    apply_phi_edge(
                        &function.blocks[succ.0],
                        Block(block_idx),
                        &is_owned,
                        &live_regs,
                        &mut edge_state,
                        Some((function, succ, &mut diagnostics)),
                    );
                }
            }
        }
    }

    // Step 3: NLL region borrow analysis (skipped completely when no borrow-shaped regs exist).
    if has_borrows {
        check_borrow_regions(function, &reachable, &is_owned, &is_borrow, callees, &mut diagnostics);
    }

    diagnostics
}

/// Analyze a slice of Typed MIR functions and return an aggregate report.
pub fn check_functions(functions: &[Function]) -> ShadowReport {
    let callees: HashMap<&str, &[bool]> = functions
        .iter()
        .map(|f| (f.name.as_str(), f.borrowed_params.as_slice()))
        .collect();
    let mut report = ShadowReport {
        functions_checked: functions.len(),
        ..Default::default()
    };
    for function in functions {
        report.non_copy_registers += function
            .kinds
            .iter()
            .filter(|shape| !is_copy_shape(shape))
            .count();
        report.borrow_registers += function
            .kinds
            .iter()
            .filter(|shape| is_borrow_shape(shape))
            .count();
        report
            .diagnostics
            .extend(check_function_with_callees(function, Some(&callees)));
    }
    report
}

fn exit_successors(exit: &Exit) -> impl Iterator<Item = Block> {
    let pair = match exit {
        Exit::Jump(target) => [Some(*target), None],
        Exit::Branch { yes, no, .. } => [Some(*yes), Some(*no)],
        Exit::Return(_) | Exit::ReturnUnit | Exit::ReturnCaptured { .. } | Exit::Trap => {
            [None, None]
        }
    };
    pair.into_iter().flatten()
}

fn apply_exit_moves(exit: &Exit, is_owned: &[bool], state: &mut RegBitSet) {
    match exit {
        Exit::Return(reg) => {
            if is_owned.get(reg.0).copied().unwrap_or(false) {
                state.set(*reg);
            }
        }
        Exit::ReturnCaptured { reply, values } => {
            if let Some(reg) = reply {
                if is_owned.get(reg.0).copied().unwrap_or(false) {
                    state.set(*reg);
                }
            }
            for reg in values {
                if is_owned.get(reg.0).copied().unwrap_or(false) {
                    state.set(*reg);
                }
            }
        }
        Exit::Branch { .. } | Exit::Jump(_) | Exit::ReturnUnit | Exit::Trap => {}
    }
}

fn check_and_apply_exit(
    function: &Function,
    block: Block,
    exit: &Exit,
    is_owned: &[bool],
    state: &mut RegBitSet,
    diagnostics: &mut Vec<BorrowDiagnostic>,
) {
    let mut check_move = |reg: Reg| {
        if !is_owned.get(reg.0).copied().unwrap_or(false) {
            return;
        }
        if state.get(reg) {
            diagnostics.push(BorrowDiagnostic {
                function: function.name.clone(),
                kind: BorrowDiagnosticKind::DoubleMove,
                reg,
                block,
                op: None,
                location: None,
                message: format!(
                    "return of already moved r{} in {} (bb{})",
                    reg.0, function.name, block.0
                ),
            });
        }
        state.set(reg);
    };

    match exit {
        Exit::Return(reg) => check_move(*reg),
        Exit::ReturnCaptured { reply, values } => {
            if let Some(reg) = reply {
                check_move(*reg);
            }
            for reg in values {
                check_move(*reg);
            }
        }
        Exit::Branch { condition, .. } => {
            if is_owned.get(condition.0).copied().unwrap_or(false) && state.get(*condition) {
                diagnostics.push(BorrowDiagnostic {
                    function: function.name.clone(),
                    kind: BorrowDiagnosticKind::UseAfterMove,
                    reg: *condition,
                    block,
                    op: None,
                    location: None,
                    message: format!(
                        "use after move of branch condition r{} in {} (bb{})",
                        condition.0, function.name, block.0
                    ),
                });
            }
        }
        Exit::Jump(_) | Exit::ReturnUnit | Exit::Trap => {}
    }
}

fn apply_phi_edge(
    succ_block: &crate::nested::BasicBlock,
    pred: Block,
    is_owned: &[bool],
    live_regs: &RegBitSet,
    edge_state: &mut RegBitSet,
    mut diag: Option<(&Function, Block, &mut Vec<BorrowDiagnostic>)>,
) {
    let mut defs = Vec::new();
    for (op_idx, op) in succ_block.operations.iter().enumerate() {
        let Op::Phi { dest, sources } = op else {
            break;
        };
        defs.push(*dest);
        if !live_regs.get(*dest) {
            continue;
        }
        if let Some((_, src)) = sources.iter().find(|(from, _)| *from == pred) {
            if is_owned.get(src.0).copied().unwrap_or(false) {
                if edge_state.get(*src) {
                    if let Some((function, succ, diagnostics)) = diag.as_mut() {
                        diagnostics.push(BorrowDiagnostic {
                            function: function.name.clone(),
                            kind: BorrowDiagnosticKind::DoubleMove,
                            reg: *src,
                            block: *succ,
                            op: Some(op_idx),
                            location: function.location(succ.0, op_idx),
                            message: format!(
                                "phi incoming r{} already moved on edge bb{} -> bb{} in {}",
                                src.0, pred.0, succ.0, function.name
                            ),
                        });
                    }
                }
                // A trivial loop-invariant pass-through Phi (all non-self
                // incoming edges carry the same SSA register) is an identity
                // alias emitted by SSA construction, not a consuming move.
                let mut distinct_non_self = None;
                let mut trivial = true;
                for &(_, candidate) in sources {
                    if candidate == *dest {
                        continue;
                    }
                    match distinct_non_self {
                        None => distinct_non_self = Some(candidate),
                        Some(prev) if prev == candidate => {}
                        Some(_) => {
                            trivial = false;
                            break;
                        }
                    }
                }
                if !trivial {
                    edge_state.set(*src);
                }
            }
        }
    }
    for dest in defs {
        edge_state.clear(dest);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::nested::{BasicBlock, Binary, Signature};
    use crate::sum_layout::Value;

    fn make_fn(
        name: &str,
        params: Vec<(Reg, ValueShape)>,
        kinds: Vec<ValueShape>,
        blocks: Vec<BasicBlock>,
        result: Option<ValueShape>,
    ) -> Function {
        Function {
            name: name.to_owned(),
            signature: Signature {
                parameters: params.iter().map(|(_, s)| s.clone()).collect(),
                result,
            },
            parameters: params.into_iter().map(|(r, _)| r).collect(),
            kinds,
            blocks,
            captures: Vec::new(),
            recoverable: false,
            file: None,
            locations: Vec::new(),const_tables:Vec::new(),borrowed_params:Vec::new(),
        }
    }

    fn borrow_shape(name: &str) -> ValueShape {
        ValueShape::Struct {
            name: format!("&{name}"),
            fields: vec![("ptr".into(), ValueShape::U64)],
        }
    }

    #[test]
    fn detects_straight_line_use_after_move() {
        let f = make_fn(
            "uam",
            vec![(Reg(0), ValueShape::HeapText)],
            vec![ValueShape::HeapText, ValueShape::U64],
            vec![BasicBlock {
                operations: vec![
                    Op::CallUnit {
                        name: "consume".into(),
                        args: vec![Reg(0)],
                    },
                    Op::Len {
                        dest: Reg(1),
                        source: Reg(0),
                    },
                ],
                exit: Some(Exit::Return(Reg(1))), fault_target: None,
            }],
            Some(ValueShape::U64),
        );
        let diags = check_function(&f);
        assert_eq!(diags.len(), 1);
        assert_eq!(diags[0].kind, BorrowDiagnosticKind::UseAfterMove);
        assert_eq!(diags[0].reg, Reg(0));
    }

    #[test]
    fn detects_double_move_in_same_call() {
        let f = make_fn(
            "dbl",
            vec![(Reg(0), ValueShape::Vector(Box::new(ValueShape::I64)))],
            vec![ValueShape::Vector(Box::new(ValueShape::I64))],
            vec![BasicBlock {
                operations: vec![Op::CallUnit {
                    name: "take_two".into(),
                    args: vec![Reg(0), Reg(0)],
                }],
                exit: Some(Exit::ReturnUnit), fault_target: None,
            }],
            None,
        );
        let diags = check_function(&f);
        assert_eq!(diags.len(), 1);
        assert_eq!(diags[0].kind, BorrowDiagnosticKind::DoubleMove);
        assert_eq!(diags[0].reg, Reg(0));
    }

    #[test]
    fn detects_conditional_branch_move_at_join() {
        let f = make_fn(
            "branch_move",
            vec![
                (Reg(0), ValueShape::Bool),
                (Reg(1), ValueShape::HeapText),
            ],
            vec![ValueShape::Bool, ValueShape::HeapText, ValueShape::U64],
            vec![
                BasicBlock {
                    operations: vec![],
                    exit: Some(Exit::Branch {
                        condition: Reg(0),
                        yes: Block(1),
                        no: Block(2),
                    }), fault_target: None,
                },
                BasicBlock {
                    operations: vec![Op::CallUnit {
                        name: "consume".into(),
                        args: vec![Reg(1)],
                    }],
                    exit: Some(Exit::Jump(Block(3))), fault_target: None,
                },
                BasicBlock {
                    operations: vec![],
                    exit: Some(Exit::Jump(Block(3))), fault_target: None,
                },
                BasicBlock {
                    operations: vec![Op::Len {
                        dest: Reg(2),
                        source: Reg(1),
                    }],
                    exit: Some(Exit::Return(Reg(2))), fault_target: None,
                },
            ],
            Some(ValueShape::U64),
        );
        let diags = check_function(&f);
        assert_eq!(diags.len(), 1);
        assert_eq!(diags[0].kind, BorrowDiagnosticKind::UseAfterMove);
        assert_eq!(diags[0].reg, Reg(1));
        assert_eq!(diags[0].block, Block(3));
    }

    #[test]
    fn detects_move_inside_loop_body_across_back_edge() {
        let f = make_fn(
            "loop_move",
            vec![
                (Reg(0), ValueShape::Bool),
                (Reg(1), ValueShape::HeapText),
            ],
            vec![ValueShape::Bool, ValueShape::HeapText],
            vec![
                BasicBlock {
                    operations: vec![],
                    exit: Some(Exit::Jump(Block(1))), fault_target: None,
                },
                BasicBlock {
                    operations: vec![Op::CallUnit {
                        name: "consume".into(),
                        args: vec![Reg(1)],
                    }],
                    exit: Some(Exit::Branch {
                        condition: Reg(0),
                        yes: Block(1),
                        no: Block(2),
                    }), fault_target: None,
                },
                BasicBlock {
                    operations: vec![],
                    exit: Some(Exit::ReturnUnit), fault_target: None,
                },
            ],
            None,
        );
        let diags = check_function(&f);
        assert_eq!(diags.len(), 1);
        assert_eq!(diags[0].kind, BorrowDiagnosticKind::DoubleMove);
        assert_eq!(diags[0].reg, Reg(1));
        assert_eq!(diags[0].block, Block(1));
    }

    #[test]
    fn allows_loop_phi_rebinding_of_vec_push() {
        let vec_i64 = ValueShape::Vector(Box::new(ValueShape::I64));
        let f = make_fn(
            "vec_loop",
            vec![(Reg(0), ValueShape::I64), (Reg(1), vec_i64.clone())],
            vec![
                ValueShape::I64,
                vec_i64.clone(),
                ValueShape::I64,
                ValueShape::I64,
                vec_i64.clone(),
                ValueShape::I64,
                ValueShape::Bool,
                vec_i64.clone(),
                ValueShape::I64,
            ],
            vec![
                BasicBlock {
                    operations: vec![
                        Op::Const {
                            dest: Reg(2),
                            value: Value::I64(0),
                        },
                        Op::Const {
                            dest: Reg(3),
                            value: Value::I64(1),
                        },
                    ],
                    exit: Some(Exit::Jump(Block(1))), fault_target: None,
                },
                BasicBlock {
                    operations: vec![
                        Op::Phi {
                            dest: Reg(4),
                            sources: vec![(Block(0), Reg(1)), (Block(2), Reg(7))],
                        },
                        Op::Phi {
                            dest: Reg(5),
                            sources: vec![(Block(0), Reg(2)), (Block(2), Reg(8))],
                        },
                        Op::Binary {
                            dest: Reg(6),
                            op: Binary::Less,
                            left: Reg(5),
                            right: Reg(0),
                        },
                    ],
                    exit: Some(Exit::Branch {
                        condition: Reg(6),
                        yes: Block(2),
                        no: Block(3),
                    }), fault_target: None,
                },
                BasicBlock {
                    operations: vec![
                        Op::VecPush {
                            dest: Reg(7),
                            source: Reg(4),
                            value: Reg(5),
                        },
                        Op::Binary {
                            dest: Reg(8),
                            op: Binary::Add,
                            left: Reg(5),
                            right: Reg(3),
                        },
                    ],
                    exit: Some(Exit::Jump(Block(1))), fault_target: None,
                },
                BasicBlock {
                    operations: vec![],
                    exit: Some(Exit::Return(Reg(4))), fault_target: None,
                },
            ],
            Some(vec_i64),
        );
        let diags = check_function(&f);
        assert!(diags.is_empty(), "unexpected diagnostics: {diags:?}");
    }

    #[test]
    fn allows_copy_types_atoms_and_clone_before_move() {
        let f = make_fn(
            "copy_and_clone",
            vec![
                (Reg(0), ValueShape::Atom),
                (Reg(1), ValueShape::HeapText),
            ],
            vec![
                ValueShape::Atom,
                ValueShape::HeapText,
                ValueShape::HeapText,
                ValueShape::U64,
            ],
            vec![BasicBlock {
                operations: vec![
                    Op::CallUnit {
                        name: "use_atom".into(),
                        args: vec![Reg(0), Reg(0)],
                    },
                    Op::Clone {
                        dest: Reg(2),
                        source: Reg(1),
                    },
                    Op::CallUnit {
                        name: "consume".into(),
                        args: vec![Reg(2)],
                    },
                    Op::Len {
                        dest: Reg(3),
                        source: Reg(1),
                    },
                ],
                exit: Some(Exit::Return(Reg(3))), fault_target: None,
            }],
            Some(ValueShape::U64),
        );
        let diags = check_function(&f);
        assert!(diags.is_empty(), "unexpected diagnostics: {diags:?}");
    }

    #[test]
    fn nll_region_detects_mutate_and_move_while_borrow_live_but_allows_after_last_use() {
        let vec_i64 = ValueShape::Vector(Box::new(ValueShape::I64));
        let ref_vec = borrow_shape("Vec");
        // r0: Vec<i64>, r1: &Vec (borrows r0), r2: i64, r3: Vec<i64> (mutated r0 while r1 still live!)
        let conflict = make_fn(
            "mutate_while_borrowed",
            vec![(Reg(0), vec_i64.clone()), (Reg(2), ValueShape::I64)],
            vec![vec_i64.clone(), ref_vec.clone(), ValueShape::I64, vec_i64.clone()],
            vec![BasicBlock {
                operations: vec![
                    Op::Field {
                        dest: Reg(1),
                        source: Reg(0),
                        index: 0,
                    },
                    Op::VecPush {
                        dest: Reg(3),
                        source: Reg(0),
                        value: Reg(2),
                    },
                    Op::CallUnit {
                        name: "read_ref".into(),
                        args: vec![Reg(1)],
                    },
                ],
                exit: Some(Exit::Return(Reg(3))), fault_target: None,
            }],
            Some(vec_i64.clone()),
        );
        let diags = check_function(&conflict);
        assert_eq!(diags.len(), 1, "got {diags:?}");
        assert_eq!(diags[0].kind, BorrowDiagnosticKind::MutateWhileBorrowed);
        assert_eq!(diags[0].reg, Reg(0));

        // NLL precision: r1's last use happens BEFORE VecPush -> no conflict!
        let nll_ok = make_fn(
            "mutate_after_borrow_last_use",
            vec![(Reg(0), vec_i64.clone()), (Reg(2), ValueShape::I64)],
            vec![vec_i64.clone(), ref_vec, ValueShape::I64, vec_i64.clone()],
            vec![BasicBlock {
                operations: vec![
                    Op::Field {
                        dest: Reg(1),
                        source: Reg(0),
                        index: 0,
                    },
                    Op::CallUnit {
                        name: "read_ref".into(),
                        args: vec![Reg(1)],
                    },
                    Op::VecPush {
                        dest: Reg(3),
                        source: Reg(0),
                        value: Reg(2),
                    },
                ],
                exit: Some(Exit::Return(Reg(3))), fault_target: None,
            }],
            Some(vec_i64),
        );
        let diags = check_function(&nll_ok);
        assert!(diags.is_empty(), "NLL should allow mutation after borrow ends: {diags:?}");
    }

    #[test]
    fn detects_escaping_local_borrow_but_allows_param_borrow_return() {
        let ref_str = borrow_shape("String");
        // Local String r0 -> borrow r1 -> return r1 (dangling!)
        let escaping = make_fn(
            "escape_local",
            vec![],
            vec![ValueShape::HeapText, ref_str.clone()],
            vec![BasicBlock {
                operations: vec![
                    Op::Const {
                        dest: Reg(0),
                        value: Value::Text("local".into()),
                    },
                    Op::Field {
                        dest: Reg(1),
                        source: Reg(0),
                        index: 0,
                    },
                ],
                exit: Some(Exit::Return(Reg(1))), fault_target: None,
            }],
            Some(ref_str.clone()),
        );
        let diags = check_function(&escaping);
        assert_eq!(diags.len(), 1, "got {diags:?}");
        assert_eq!(diags[0].kind, BorrowDiagnosticKind::EscapingBorrow);

        // Parameter String r0 -> borrow r1 -> return r1 (valid lifetime tied to caller param)
        let param_ok = make_fn(
            "borrow_param",
            vec![(Reg(0), ValueShape::HeapText)],
            vec![ValueShape::HeapText, ref_str.clone()],
            vec![BasicBlock {
                operations: vec![Op::Field {
                    dest: Reg(1),
                    source: Reg(0),
                    index: 0,
                }],
                exit: Some(Exit::Return(Reg(1))), fault_target: None,
            }],
            Some(ref_str),
        );
        let diags = check_function(&param_ok);
        assert!(diags.is_empty(), "param borrow return should be allowed: {diags:?}");
    }
}
