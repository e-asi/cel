//! MEM-08 / MEM-09 / Pillar 3 (#26): Typed MIR Last-Use & Whole-CFG Read-Only Projection Clone Elision.
//!
//! 1. Dense word-packed `BitSet` backward liveness eliminates `HashSet<Reg>` churn and $O(K^2)$ budget bailouts.
//! 2. Alias-root indexed conflict tracking replaces $O(K^2)$ `replaced_sources` linear scans.
//! 3. Whole-CFG forward `ReadOnlyProjection` closure elides clones across `Exit::Branch` (`if/match`),
//!    loop headers/back-edges, non-escaping composite projections (`Field`, `Extract`, `Index`, `MapGet`, `Slice`),
//!    and interprocedurally inferred `borrowed_params` / read-only builtins (e.g. `lists:sort/2`, `vec:filter`).

use crate::nested::{self, Exit, Function, Op, Reg};
use crate::sum_layout::ValueShape;
use std::collections::{HashMap, HashSet, VecDeque};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CloneElisionStats {
    pub clones_elided: usize,
    pub vec_clones_elided: usize,
    pub text_clones_elided: usize,
}

impl CloneElisionStats {
    pub fn total(&self) -> usize {
        self.clones_elided + self.vec_clones_elided + self.text_clones_elided
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct DenseRegSet {
    words: Vec<u64>,
}

impl DenseRegSet {
    #[inline]
    fn new(num_regs: usize) -> Self {
        Self {
            words: vec![0u64; num_regs.div_ceil(64)],
        }
    }

    #[inline]
    fn insert(&mut self, r: Reg) -> bool {
        let w = r.0 / 64;
        if w >= self.words.len() {
            return false;
        }
        let mask = 1u64 << (r.0 % 64);
        let prev = self.words[w];
        self.words[w] = prev | mask;
        (prev & mask) == 0
    }

    #[inline]
    fn remove(&mut self, r: Reg) {
        let w = r.0 / 64;
        if w < self.words.len() {
            self.words[w] &= !(1u64 << (r.0 % 64));
        }
    }

    #[inline]
    fn contains(&self, r: Reg) -> bool {
        let w = r.0 / 64;
        w < self.words.len() && ((self.words[w] >> (r.0 % 64)) & 1) != 0
    }

    #[inline]
    fn union_with(&mut self, other: &Self) {
        for (a, &b) in self.words.iter_mut().zip(&other.words) {
            *a |= b;
        }
    }

    #[inline]
    fn union_minus(&mut self, src: &Self, minus: &Self) {
        for ((dst, &s), &m) in self.words.iter_mut().zip(&src.words).zip(&minus.words) {
            *dst |= s & !m;
        }
    }

    #[inline]
    fn intersects(&self, other: &Self) -> bool {
        self.words
            .iter()
            .zip(&other.words)
            .any(|(&a, &b)| (a & b) != 0)
    }

    fn to_hash_set(&self) -> HashSet<Reg> {
        let mut out = HashSet::new();
        for (wi, &word) in self.words.iter().enumerate() {
            let mut w = word;
            while w != 0 {
                let bit = w.trailing_zeros() as usize;
                out.insert(Reg(wi * 64 + bit));
                w &= w - 1;
            }
        }
        out
    }
}

pub fn clone_elision_enabled() -> bool {
    !matches!(
        std::env::var("CEL_CLONE_ELISION").as_deref(),
        Ok("0" | "false" | "FALSE" | "off" | "OFF")
    )
}

pub fn elide_redundant_clones(functions: &mut [Function]) -> CloneElisionStats {
    elide_redundant_clones_with_switch(functions, clone_elision_enabled())
}

pub fn elide_redundant_clones_with_switch(
    functions: &mut [Function],
    enabled: bool,
) -> CloneElisionStats {
    let mut stats = CloneElisionStats::default();
    if !enabled {
        return stats;
    }
    for f in functions {
        elide_function(f, &mut stats);
    }
    stats
}

pub fn elide_readonly_borrow_clones(functions: &mut [Function]) -> CloneElisionStats {
    elide_readonly_borrow_clones_with_switch(functions, clone_elision_enabled())
}

pub fn elide_readonly_borrow_clones_with_switch(
    functions: &mut [Function],
    enabled: bool,
) -> CloneElisionStats {
    let mut stats = CloneElisionStats::default();
    if !enabled {
        return stats;
    }
    let callee_borrows: HashMap<String, Vec<bool>> = functions
        .iter()
        .filter(|f| !f.borrowed_params.is_empty())
        .map(|f| (f.name.clone(), f.borrowed_params.clone()))
        .collect();
    for f in functions {
        elide_readonly_borrow_function(f, &callee_borrows, &mut stats);
    }
    stats
}

fn exit_uses_bitset(exit: &Exit, out: &mut DenseRegSet) {
    match exit {
        Exit::Return(r) => {
            out.insert(*r);
        }
        Exit::ReturnCaptured { reply, values } => {
            if let Some(r) = reply {
                out.insert(*r);
            }
            for &v in values {
                out.insert(v);
            }
        }
        Exit::Branch { condition, .. } => {
            out.insert(*condition);
        }
        Exit::ReturnUnit | Exit::Jump(_) | Exit::Trap => {}
    }
}

fn elide_function(f: &mut Function, stats: &mut CloneElisionStats) {
    if f.blocks.is_empty() || f.kinds.is_empty() {
        return;
    }
    let has_clone_candidate = f.blocks.iter().any(|b| {
        b.operations
            .iter()
            .any(|op| matches!(op, Op::Clone { .. } | Op::VecClone { .. } | Op::TextClone { .. }))
    });
    if !has_clone_candidate {
        return;
    }

    let nregs = f.kinds.len();
    let mut def_counts = vec![0usize; nregs];
    for &p in &f.parameters {
        if p.0 < nregs {
            def_counts[p.0] += 1;
        }
    }
    for block in &f.blocks {
        for op in &block.operations {
            for r in nested::defined_register_iter(op) {
                if r.0 < nregs {
                    def_counts[r.0] += 1;
                }
            }
        }
    }

    let Some(live_out) = compute_liveness_bitset(f) else {
        return;
    };
    let alias_facts = crate::alias_safety::FunctionAliasFacts::analyze(f);

    let mut pending_stats = CloneElisionStats::default();
    let mut replacements: HashMap<Reg, Reg> = HashMap::new();
    let mut replaced_exact = DenseRegSet::new(nregs);
    let mut replaced_list: Vec<Reg> = Vec::new();
    let mut removed_ops: HashSet<(usize, usize)> = HashSet::new();

    for (block_idx, block) in f.blocks.iter().enumerate() {
        let mut live = live_out[block_idx].clone();
        if let Some(exit) = &block.exit {
            exit_uses_bitset(exit, &mut live);
        }

        for (op_idx, op) in block.operations.iter().enumerate().rev() {
            if matches!(op, Op::Phi { .. }) {
                for d in nested::defined_register_iter(op) {
                    live.remove(d);
                }
                continue;
            }
            let candidate = match op {
                Op::Clone { dest, source } => Some((*dest, *source, 0u8)),
                Op::VecClone { dest, source } => Some((*dest, *source, 1u8)),
                Op::TextClone { dest, source } => Some((*dest, *source, 2u8)),
                _ => None,
            };

            if let Some((dest, source, kind)) = candidate {
                live.remove(dest);
                let same_kind =
                    dest.0 < nregs && source.0 < nregs && f.kinds[dest.0] == f.kinds[source.0];
                let already_replaced = replaced_exact.contains(source)
                    || replaced_list
                        .iter()
                        .any(|&prev| alias_facts.may_share_handle(prev, source));
                let ssa_ok = dest != source
                    && def_counts[dest.0] == 1
                    && def_counts[source.0] == 1
                    && !replacements.contains_key(&dest)
                    && !already_replaced;
                if same_kind && ssa_ok && !live.contains(source) {
                    let live_set = live.to_hash_set();
                    if alias_facts.can_elide_clone(source, &live_set) {
                        replacements.insert(dest, source);
                        if replaced_exact.insert(source) {
                            replaced_list.push(source);
                        }
                        removed_ops.insert((block_idx, op_idx));
                        match kind {
                            0 => pending_stats.clones_elided += 1,
                            1 => pending_stats.vec_clones_elided += 1,
                            _ => pending_stats.text_clones_elided += 1,
                        }
                        live.insert(source);
                        continue;
                    }
                }
            }

            for d in nested::defined_register_iter(op) {
                live.remove(d);
            }
            for u in nested::operand_iter(op) {
                live.insert(u);
            }
        }
    }

    apply_replacements_and_compact(f, &replacements, &removed_ops, pending_stats, stats);
}

fn resolve_reg(mut r: Reg, map: &HashMap<Reg, Reg>) -> Reg {
    let mut steps = 0usize;
    while let Some(&next) = map.get(&r) {
        r = next;
        steps += 1;
        if steps > map.len() {
            break;
        }
    }
    r
}

fn is_readonly_builtin_callee(name: &str) -> bool {
    crate::codecs::is_builtin(name)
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
                | nested::STACKTRACE
                | nested::CODE_APPLY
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

fn is_trivial_passthrough_phi(
    dest: Reg,
    sources: &[(nested::Block, Reg)],
    replacements: &HashMap<Reg, Reg>,
) -> bool {
    let resolved_dest = resolve_reg(dest, replacements);
    let mut distinct_non_self = None;
    for &(_, candidate) in sources {
        let rc = resolve_reg(candidate, replacements);
        if candidate == dest || rc == resolved_dest {
            continue;
        }
        match distinct_non_self {
            None => distinct_non_self = Some(rc),
            Some(prev) if prev == rc => {}
            Some(_) => return false,
        }
    }
    true
}

fn compute_transitively_live_regs(f: &Function) -> DenseRegSet {
    let mut live = DenseRegSet::new(f.kinds.len());
    let mut phis: Vec<(Reg, &[(nested::Block, Reg)])> = Vec::new();
    for block in &f.blocks {
        for op in &block.operations {
            if let Op::Phi { dest, sources } = op {
                phis.push((*dest, sources.as_slice()));
                continue;
            }
            for reg in nested::operand_iter(op) {
                live.insert(reg);
            }
        }
        if let Some(exit) = &block.exit {
            exit_uses_bitset(exit, &mut live);
        }
    }
    let mut changed = true;
    while changed {
        changed = false;
        for &(dest, sources) in &phis {
            if !live.contains(dest) {
                continue;
            }
            for &(_, src) in sources {
                if live.insert(src) {
                    changed = true;
                }
            }
        }
    }
    live
}

fn is_fresh_owned_readonly_builtin(name: &str) -> bool {
    crate::codecs::is_builtin(name)
        || matches!(
            name,
            "str_concat"
                | "str_clone"
                | "vec_clone"
                | "vec_from"
                | "clone"
                | "map_keys"
                | "map_values"
                | "map_entries"
                | "binary_concat"
                | "to_string"
                | "__cel_format_values"
        )
}

/// Classify whether `op` only reads operands in `proj_set` without letting any non-copy handle
/// escape outside `proj_set` (adding any derived non-copy projection registers into `new_proj`).
fn check_proj_readonly_op(
    op: &Op,
    kinds: &[ValueShape],
    proj_set: &DenseRegSet,
    replacements: &HashMap<Reg, Reg>,
    callee_borrows: &HashMap<String, Vec<bool>>,
    mut add_proj: impl FnMut(Reg),
) -> bool {
    let in_proj = |r: Reg| proj_set.contains(resolve_reg(r, replacements));
    let is_copy_reg = |r: Reg| {
        kinds
            .get(r.0)
            .is_some_and(|s| s.is_copy_value() && !s.contains_heap())
    };

    match op {
        Op::Len { .. }
        | Op::Capacity { .. }
        | Op::TextQuery { .. }
        | Op::Equal { .. }
        | Op::Binary { .. }
        | Op::Unary { .. }
        | Op::Test { .. }
        | Op::Clone { .. }
        | Op::VecClone { .. }
        | Op::TextClone { .. }
        | Op::TextConcat { .. }
        | Op::BinaryConcat { .. }
        | Op::VecFrom { .. }
        | Op::VecNew { .. } => true,

        Op::Field { dest, source, .. }
        | Op::Extract { dest, source, .. } => {
            if in_proj(*source) && !is_copy_reg(*dest) {
                add_proj(*dest);
            }
            true
        }
        Op::Index {
            dest,
            source,
            index,
        } => {
            if in_proj(*index) && !is_copy_reg(*index) {
                return false;
            }
            if in_proj(*source) && !is_copy_reg(*dest) {
                add_proj(*dest);
            }
            true
        }
        Op::MapGet { dest, source, key } => {
            let _ = key;
            if in_proj(*source) && !is_copy_reg(*dest) {
                add_proj(*dest);
            }
            true
        }
        Op::Slice {
            dest,
            source,
            start,
            end,
        } => {
            let _ = (start, end);
            if in_proj(*source) && !is_copy_reg(*dest) {
                add_proj(*dest);
            }
            true
        }
        Op::VecExtend { source, other, .. } => {
            // `source` is mutated, `other` is only read and cloned/copied into `source`.
            !in_proj(*source) && {
                let _ = other;
                true
            }
        }
        Op::TextSplice {
            source,
            replacement,
            ..
        } => !in_proj(*source) && {
            let _ = replacement;
            true
        },
        Op::MapPut {
            source, key, value, ..
        } => {
            let _ = key;
            // `key` is read-only; `source` is mutated and `value` is moved into the map.
            !in_proj(*source) && !in_proj(*value)
        }
        Op::MapRemove { source, key, .. } => {
            let _ = key;
            !in_proj(*source)
        }
        Op::CallUnit { name, args } => {
            let all_ro = is_readonly_builtin_callee(name);
            let bp = callee_borrows.get(name.as_str());
            for (idx, &arg) in args.iter().enumerate() {
                if in_proj(arg) {
                    let param_ro =
                        all_ro || bp.and_then(|v| v.get(idx).copied()).unwrap_or(false);
                    if !param_ro {
                        return false;
                    }
                }
            }
            true
        }
        Op::Call { dest, name, args } => {
            let all_ro = is_readonly_builtin_callee(name);
            let bp = callee_borrows.get(name.as_str());
            let mut any_proj_arg = false;
            for (idx, &arg) in args.iter().enumerate() {
                if in_proj(arg) {
                    any_proj_arg = true;
                    let param_ro =
                        all_ro || bp.and_then(|v| v.get(idx).copied()).unwrap_or(false);
                    if !param_ro {
                        return false;
                    }
                }
            }
            if any_proj_arg && !is_copy_reg(*dest) && !is_fresh_owned_readonly_builtin(name) {
                if all_ro {
                    // Pattern projection / slice / map_get / vec_get builtin: track output in `proj_set`.
                    add_proj(*dest);
                } else {
                    // User function returning a non-copy value could potentially return an uncloned projection.
                    return false;
                }
            }
            true
        }
        Op::Phi { dest, sources } => {
            if sources.iter().any(|&(_, s)| in_proj(s)) {
                if !is_trivial_passthrough_phi(*dest, sources, replacements) {
                    return false;
                }
                if !is_copy_reg(*dest) {
                    add_proj(*dest);
                }
            }
            true
        }
        _ => {
            // Any other op (Record, Array, Make, WithField, WithIndex, VecPush, etc.) moves or mutates operands.
            !nested::operand_iter(op).any(in_proj)
        }
    }
}

/// True iff `op` does NOT mutate or consume-move any register sharing a handle with `root_src`.
fn op_preserves_root_immutably(
    op: &Op,
    root_aliases: &DenseRegSet,
    replacements: &HashMap<Reg, Reg>,
    callee_borrows: &HashMap<String, Vec<bool>>,
) -> bool {
    let aliases_root = |r: Reg| {
        let rr = resolve_reg(r, replacements);
        root_aliases.contains(r) || root_aliases.contains(rr)
    };
    match op {
        Op::Const { .. }
        | Op::MapNew { .. }
        | Op::BinaryNew { .. }
        | Op::Len { .. }
        | Op::Capacity { .. }
        | Op::Clone { .. }
        | Op::VecClone { .. }
        | Op::TextClone { .. }
        | Op::VecFrom { .. }
        | Op::Field { .. }
        | Op::Test { .. }
        | Op::Extract { .. }
        | Op::Unary { .. }
        | Op::VecNew { .. }
        | Op::Equal { .. }
        | Op::Binary { .. }
        | Op::TextConcat { .. }
        | Op::BinaryConcat { .. }
        | Op::TextQuery { .. }
        | Op::Index { .. }
        | Op::Slice { .. }
        | Op::MapGet { .. }
        | Op::Phi { .. } => true,

        Op::WithIndex {
            source: s,
            value: v,
            ..
        }
        | Op::VecInsert {
            source: s,
            value: v,
            ..
        }
        | Op::WithField {
            source: s,
            value: v,
            ..
        }
        | Op::VecPush {
            source: s,
            value: v,
            ..
        }
        | Op::BinaryPush {
            source: s,
            value: v,
            ..
        }
        | Op::MapPut {
            source: s,
            value: v,
            ..
        } => !aliases_root(*s) && !aliases_root(*v),

        Op::MapRemove { source: s, .. }
        | Op::VecReserve { source: s, .. }
        | Op::VecClear { source: s, .. }
        | Op::VecReverse { source: s, .. }
        | Op::VecPop { source: s, .. }
        | Op::VecExtend { source: s, .. }
        | Op::VecTruncate { source: s, .. }
        | Op::TextTruncate { source: s, .. }
        | Op::VecSwap { source: s, .. }
        | Op::VecRemove { source: s, .. }
        | Op::TextSplice { source: s, .. } => !aliases_root(*s),

        Op::Call { name, args, .. } | Op::CallUnit { name, args } => {
            let all_ro = is_readonly_builtin_callee(name);
            if all_ro {
                return true;
            }
            let bp = callee_borrows.get(name.as_str());
            for (idx, &arg) in args.iter().enumerate() {
                if aliases_root(arg) {
                    let param_ro = bp.and_then(|v| v.get(idx).copied()).unwrap_or(false);
                    if !param_ro {
                        return false;
                    }
                }
            }
            true
        }

        // Moving `root_src` into a freshly constructed aggregate/variant could hand exclusive
        // ownership to a downstream consumer that mutates it while `proj_set` is still live.
        Op::Array { elements, .. } | Op::Record { fields: elements, .. } => {
            !elements.iter().copied().any(aliases_root)
        }
        Op::Make { payload, .. } => !payload.iter().copied().any(aliases_root),
    }
}

#[allow(clippy::too_many_arguments)]
fn can_elide_readonly_borrow(
    f: &Function,
    block_idx: usize,
    op_idx: usize,
    dest: Reg,
    source: Reg,
    def_counts: &[usize],
    live_regs: &DenseRegSet,
    live_in: &[DenseRegSet],
    live_out: &[DenseRegSet],
    edge_uses: &[DenseRegSet],
    alias_facts: &crate::alias_safety::FunctionAliasFacts,
    callee_borrows: &HashMap<String, Vec<bool>>,
    replacements: &HashMap<Reg, Reg>,
    removed_ops: &HashSet<(usize, usize)>,
) -> bool {
    let root_src = resolve_reg(source, replacements);
    if root_src == dest {
        return false;
    }
    let nregs = f.kinds.len();
    let nblocks = f.blocks.len();

    // Step 1: Build the closed transitive ReadOnlyProjection set `proj_set` starting at `{dest}`.
    let mut proj_set = DenseRegSet::new(nregs);
    proj_set.insert(dest);

    loop {
        let mut added = false;
        for (b_i, blk) in f.blocks.iter().enumerate() {
            for (o_i, op) in blk.operations.iter().enumerate() {
                if removed_ops.contains(&(b_i, o_i)) || (b_i == block_idx && o_i == op_idx) {
                    continue;
                }
                let uses_proj = match op {
                    Op::Phi { dest: pd, sources } => {
                        live_regs.contains(*pd)
                            && sources
                                .iter()
                                .any(|&(_, s)| proj_set.contains(resolve_reg(s, replacements)))
                    }
                    _ => nested::operand_iter(op)
                        .any(|u| proj_set.contains(resolve_reg(u, replacements))),
                };
                if !uses_proj {
                    continue;
                }
                let mut newly = Vec::new();
                if !check_proj_readonly_op(
                    op,
                    &f.kinds,
                    &proj_set,
                    replacements,
                    callee_borrows,
                    |d| newly.push(d),
                ) {
                    return false;
                }
                for d in newly {
                    if d.0 >= nregs || def_counts[d.0] != 1 {
                        return false;
                    }
                    if proj_set.insert(d) {
                        added = true;
                    }
                }
            }
            if let Some(exit) = &blk.exit {
                match exit {
                    Exit::Return(r) => {
                        if proj_set.contains(resolve_reg(*r, replacements)) {
                            return false;
                        }
                    }
                    Exit::ReturnCaptured { reply, values } => {
                        if reply
                            .iter()
                            .chain(values.iter())
                            .any(|&r| proj_set.contains(resolve_reg(r, replacements)))
                        {
                            return false;
                        }
                    }
                    Exit::Branch { .. } | Exit::Jump(_) | Exit::ReturnUnit | Exit::Trap => {}
                }
            }
        }
        if !added {
            break;
        }
    }

    // Also include any uncompacted register `r` whose `resolve_reg(r)` is in `proj_set`, so
    // `live_in` / `live_out` intersections remain exact before register compaction.
    for r_id in 0..nregs {
        let r = Reg(r_id);
        let rr = resolve_reg(r, replacements);
        if proj_set.contains(rr) {
            proj_set.insert(r);
        }
    }

    // Build closed `root_aliases`: registers sharing a heap handle with `root_src` (including
    // through SSA `Op::Phi` nodes whose `FunctionAliasFacts` ran prior to eliding `dest = Clone(source)`).
    let is_copy_reg = |r: Reg| {
        f.kinds
            .get(r.0)
            .is_some_and(|s| s.is_copy_value() && !s.contains_heap())
    };
    let mut root_aliases = DenseRegSet::new(nregs);
    for r_id in 0..nregs {
        let r = Reg(r_id);
        let rr = resolve_reg(r, replacements);
        if rr == root_src || rr == source || alias_facts.may_share_handle(rr, root_src) {
            root_aliases.insert(r);
            root_aliases.insert(rr);
        }
    }
    loop {
        let mut alias_added = false;
        for (b_i, blk) in f.blocks.iter().enumerate() {
            for (o_i, op) in blk.operations.iter().enumerate() {
                if removed_ops.contains(&(b_i, o_i)) || (b_i == block_idx && o_i == op_idx) {
                    continue;
                }
                let in_ra = |r: Reg| {
                    let rr = resolve_reg(r, replacements);
                    root_aliases.contains(r) || root_aliases.contains(rr)
                };
                match op {
                    Op::Phi { dest: d, sources } if live_regs.contains(*d) && !is_copy_reg(*d) => {
                        if sources.iter().any(|&(_, s)| in_ra(s)) && root_aliases.insert(*d) {
                            alias_added = true;
                        }
                    }
                    Op::Field {
                        dest: d,
                        source: s,
                        ..
                    }
                    | Op::Extract {
                        dest: d,
                        source: s,
                        ..
                    } if !is_copy_reg(*d) => {
                        if in_ra(*s) && root_aliases.insert(*d) {
                            alias_added = true;
                        }
                    }
                    Op::WithField {
                        dest: d,
                        source: s,
                        value: v,
                        ..
                    } if !is_copy_reg(*d) => {
                        if (in_ra(*s) || in_ra(*v)) && root_aliases.insert(*d) {
                            alias_added = true;
                        }
                    }
                    Op::Call { dest: d, name, args }
                        if !is_copy_reg(*d)
                            && is_readonly_builtin_callee(name)
                            && !is_fresh_owned_readonly_builtin(name)
                            && args.iter().copied().any(in_ra)
                            && root_aliases.insert(*d) =>
                    {
                        alias_added = true;
                    }
                    _ => {}
                }
            }
        }
        for r_id in 0..nregs {
            let r = Reg(r_id);
            let rr = resolve_reg(r, replacements);
            if root_aliases.contains(rr) && root_aliases.insert(r) {
                alias_added = true;
            }
        }
        if !alias_added {
            break;
        }
    }

    // Step 2: Check forward paths from `(block_idx, op_idx + 1)` across all reachable blocks
    // (including `Exit::Branch` arms and loop back-edges) where `proj_set` remains live.
    let inspect_slice = |b_i: usize, start_op: usize| -> Result<bool, ()> {
        let blk = &f.blocks[b_i];
        let proj_live_after_block =
            live_out[b_i].intersects(&proj_set) || edge_uses[b_i].intersects(&proj_set);
        let last_proj_use = if proj_live_after_block {
            Some(blk.operations.len())
        } else {
            let exit_uses_proj = match &blk.exit {
                Some(Exit::Branch { condition, .. }) => {
                    proj_set.contains(resolve_reg(*condition, replacements))
                }
                _ => false,
            };
            if exit_uses_proj {
                Some(blk.operations.len())
            } else {
                let mut last = None;
                for (idx, op_j) in blk.operations.iter().enumerate().skip(start_op) {
                    if removed_ops.contains(&(b_i, idx)) || matches!(op_j, Op::Phi { .. }) {
                        continue;
                    }
                    if nested::operand_iter(op_j)
                        .any(|u| proj_set.contains(resolve_reg(u, replacements)))
                    {
                        last = Some(idx);
                    }
                }
                last
            }
        };

        let Some(limit_inclusive) = last_proj_use else {
            return Ok(false);
        };
        let end_idx = limit_inclusive.min(blk.operations.len().saturating_sub(1));
        if start_op <= end_idx && !blk.operations.is_empty() {
            for (idx, op_j) in blk.operations.iter().enumerate().take(end_idx + 1).skip(start_op) {
                if removed_ops.contains(&(b_i, idx)) {
                    continue;
                }
                if nested::defined_register_iter(op_j).any(|d| d == source || d == root_src) {
                    return Err(());
                }
                if !op_preserves_root_immutably(
                    op_j,
                    &root_aliases,
                    replacements,
                    callee_borrows,
                ) {
                    return Err(());
                }
            }
        }
        Ok(proj_live_after_block)
    };

    let Ok(live_past_origin) = inspect_slice(block_idx, op_idx + 1) else {
        return false;
    };
    if !live_past_origin {
        return true;
    }

    let mut visited = vec![false; nblocks];
    let mut queue = VecDeque::new();
    let visit_out_edges = |from_b: usize,
                           visited: &mut [bool],
                           queue: &mut VecDeque<usize>|
     -> bool {
        let Some(exit) = &f.blocks[from_b].exit else {
            return false;
        };
        let mut succs = [0usize; 3];
        let mut succ_count = match exit {
            Exit::Jump(t) => {
                succs[0] = t.0;
                1
            }
            Exit::Branch { yes, no, .. } => {
                succs[0] = yes.0;
                if no.0 != yes.0 {
                    succs[1] = no.0;
                    2
                } else {
                    1
                }
            }
            Exit::Return(_) | Exit::ReturnCaptured { .. } | Exit::ReturnUnit | Exit::Trap => 0,
        };
        if let Some(ft) = f.blocks[from_b].fault_target {
            if !succs[..succ_count].contains(&ft.0) {
                succs[succ_count] = ft.0;
                succ_count += 1;
            }
        }
        for &succ in &succs[..succ_count] {
            if succ >= nblocks {
                return false;
            }
            let mut phi_uses_or_defs_proj = false;
            for op in &f.blocks[succ].operations {
                let Op::Phi { dest: pd, sources } = op else {
                    break;
                };
                if !live_regs.contains(*pd) {
                    continue;
                }
                if proj_set.contains(*pd)
                    || sources.iter().any(|&(p, s)| {
                        p.0 == from_b && proj_set.contains(resolve_reg(s, replacements))
                    })
                {
                    phi_uses_or_defs_proj = true;
                    break;
                }
            }
            if !live_in[succ].intersects(&proj_set) && !phi_uses_or_defs_proj {
                continue;
            }
            // Validate all incoming `Op::Phi` edges on `from_b -> succ` (including loop back-edges):
            // a live non-trivial `Op::Phi` consumes/moves its incoming operand on the edge, so if
            // that operand aliases `root_src` while `proj_set` remains live across the edge, eliding
            // `Clone` would create a `UseAfterMove`/`DoubleMove` or expose loop mutations to `proj_set`.
            for op in &f.blocks[succ].operations {
                let Op::Phi { dest: pd, sources } = op else {
                    break;
                };
                if *pd == source || *pd == root_src {
                    return false;
                }
                if !live_regs.contains(*pd) {
                    continue;
                }
                if let Some(&(_, incoming_s)) = sources.iter().find(|&&(p, _)| p.0 == from_b) {
                    let rs = resolve_reg(incoming_s, replacements);
                    if (root_aliases.contains(incoming_s) || root_aliases.contains(rs))
                        && !is_trivial_passthrough_phi(*pd, sources, replacements)
                    {
                        return false;
                    }
                }
            }
            if !visited[succ] {
                visited[succ] = true;
                queue.push_back(succ);
            }
        }
        true
    };

    if !visit_out_edges(block_idx, &mut visited, &mut queue) {
        return false;
    }

    while let Some(cur_b) = queue.pop_front() {
        let Ok(live_past_cur) = inspect_slice(cur_b, 0) else {
            return false;
        };
        if live_past_cur && !visit_out_edges(cur_b, &mut visited, &mut queue) {
            return false;
        }
    }

    true
}

fn elide_readonly_borrow_function(
    f: &mut Function,
    callee_borrows: &HashMap<String, Vec<bool>>,
    stats: &mut CloneElisionStats,
) {
    if f.blocks.is_empty() || f.kinds.is_empty() {
        return;
    }
    let has_clone_candidate = f.blocks.iter().any(|b| {
        b.operations
            .iter()
            .any(|op| matches!(op, Op::Clone { .. } | Op::VecClone { .. } | Op::TextClone { .. }))
    });
    if !has_clone_candidate {
        return;
    }

    let nregs = f.kinds.len();
    let mut def_counts = vec![0usize; nregs];
    for &p in &f.parameters {
        if p.0 < nregs {
            def_counts[p.0] += 1;
        }
    }
    for block in &f.blocks {
        for op in &block.operations {
            for r in nested::defined_register_iter(op) {
                if r.0 < nregs {
                    def_counts[r.0] += 1;
                }
            }
        }
    }

    let Some((live_in, live_out, edge_uses)) = compute_liveness_full_bitset(f) else {
        return;
    };
    let live_regs = compute_transitively_live_regs(f);
    let alias_facts = crate::alias_safety::FunctionAliasFacts::analyze(f);

    let mut pending_stats = CloneElisionStats::default();
    let mut replacements: HashMap<Reg, Reg> = HashMap::new();
    let mut removed_ops: HashSet<(usize, usize)> = HashSet::new();

    // Forward block/op scan so outer container borrow clones elide cleanly alongside inner projections.
    for (block_idx, block) in f.blocks.iter().enumerate() {
        for (op_idx, op) in block.operations.iter().enumerate() {
            let candidate = match op {
                Op::Clone { dest, source } => Some((*dest, *source, 0u8)),
                Op::VecClone { dest, source } => Some((*dest, *source, 1u8)),
                Op::TextClone { dest, source } => Some((*dest, *source, 2u8)),
                _ => None,
            };
            let Some((dest, source, kind)) = candidate else {
                continue;
            };
            let same_kind =
                dest.0 < nregs && source.0 < nregs && f.kinds[dest.0] == f.kinds[source.0];
            let root_src = resolve_reg(source, &replacements);
            let ssa_ok = dest != source
                && def_counts[dest.0] == 1
                && def_counts[source.0] == 1
                && def_counts[root_src.0] == 1
                && !replacements.contains_key(&dest);
            if same_kind
                && ssa_ok
                && can_elide_readonly_borrow(
                    f,
                    block_idx,
                    op_idx,
                    dest,
                    source,
                    &def_counts,
                    &live_regs,
                    &live_in,
                    &live_out,
                    &edge_uses,
                    &alias_facts,
                    callee_borrows,
                    &replacements,
                    &removed_ops,
                )
            {
                let target = resolve_reg(source, &replacements);
                replacements.insert(dest, target);
                removed_ops.insert((block_idx, op_idx));
                match kind {
                    0 => pending_stats.clones_elided += 1,
                    1 => pending_stats.vec_clones_elided += 1,
                    _ => pending_stats.text_clones_elided += 1,
                }
            }
        }
    }

    apply_replacements_and_compact(f, &replacements, &removed_ops, pending_stats, stats);
}

fn apply_replacements_and_compact(
    f: &mut Function,
    replacements: &HashMap<Reg, Reg>,
    removed_ops: &HashSet<(usize, usize)>,
    pending_stats: CloneElisionStats,
    stats: &mut CloneElisionStats,
) {
    if replacements.is_empty() {
        return;
    }

    let mut resolved = HashMap::with_capacity(replacements.len());
    let mut chain = Vec::new();
    for &start in replacements.keys() {
        if resolved.contains_key(&start) {
            continue;
        }
        let mut cur = start;
        chain.clear();
        while let Some(&next) = replacements.get(&cur) {
            if let Some(&root) = resolved.get(&cur) {
                cur = root;
                break;
            }
            chain.push(cur);
            cur = next;
            if chain.len() > replacements.len() {
                return;
            }
        }
        for &reg in &chain {
            resolved.insert(reg, cur);
        }
    }

    stats.clones_elided += pending_stats.clones_elided;
    stats.vec_clones_elided += pending_stats.vec_clones_elided;
    stats.text_clones_elided += pending_stats.text_clones_elided;
    let remap = |r: &mut Reg| {
        if let Some(&target) = resolved.get(r) {
            *r = target;
        }
    };

    let sync_locs = f.locations.len() == f.blocks.len();
    for (block_idx, block) in f.blocks.iter_mut().enumerate() {
        let mut kept = Vec::with_capacity(block.operations.len());
        let mut kept_locs = if sync_locs {
            Vec::with_capacity(f.locations[block_idx].len())
        } else {
            Vec::new()
        };
        let old_locs = if sync_locs {
            std::mem::take(&mut f.locations[block_idx])
        } else {
            Vec::new()
        };
        let mut loc_iter = old_locs.into_iter();
        for (op_idx, mut op) in block.operations.drain(..).enumerate() {
            let loc = loc_iter.next();
            if removed_ops.contains(&(block_idx, op_idx)) {
                continue;
            }
            remap_op_operands(&mut op, &resolved);
            kept.push(op);
            if sync_locs {
                if let Some(l) = loc {
                    kept_locs.push(l);
                }
            }
        }
        block.operations = kept;
        if sync_locs {
            f.locations[block_idx] = kept_locs;
        }

        if let Some(exit) = &mut block.exit {
            match exit {
                Exit::Return(r) => remap(r),
                Exit::ReturnCaptured { reply, values } => {
                    if let Some(r) = reply {
                        remap(r);
                    }
                    for v in values {
                        remap(v);
                    }
                }
                Exit::Branch { condition, .. } => remap(condition),
                Exit::ReturnUnit | Exit::Jump(_) | Exit::Trap => {}
            }
        }
    }

    let mut new_id: HashMap<Reg, Reg> = HashMap::with_capacity(f.kinds.len());
    let mut new_kinds = Vec::with_capacity(f.kinds.len());
    for (old_idx, kind) in f.kinds.iter().enumerate() {
        let old_reg = Reg(old_idx);
        if resolved.contains_key(&old_reg) {
            continue;
        }
        let next = Reg(new_kinds.len());
        new_id.insert(old_reg, next);
        new_kinds.push(kind.clone());
    }
    f.kinds = new_kinds;
    for param in &mut f.parameters {
        if let Some(&r) = new_id.get(param) {
            *param = r;
        }
    }
    for block in &mut f.blocks {
        for op in &mut block.operations {
            remap_op_defs(op, &new_id);
            remap_op_operands(op, &new_id);
        }
        if let Some(exit) = &mut block.exit {
            match exit {
                Exit::Return(r) => {
                    if let Some(&nr) = new_id.get(r) {
                        *r = nr;
                    }
                }
                Exit::ReturnCaptured { reply, values } => {
                    if let Some(r) = reply {
                        if let Some(&nr) = new_id.get(r) {
                            *r = nr;
                        }
                    }
                    for v in values {
                        if let Some(&nr) = new_id.get(v) {
                            *v = nr;
                        }
                    }
                }
                Exit::Branch { condition, .. } => {
                    if let Some(&nr) = new_id.get(condition) {
                        *condition = nr;
                    }
                }
                Exit::ReturnUnit | Exit::Jump(_) | Exit::Trap => {}
            }
        }
    }
}

pub(crate) fn remap_op_defs(op: &mut Op, map: &HashMap<Reg, Reg>) {
    let r = |reg: &mut Reg| {
        if let Some(&target) = map.get(reg) {
            *reg = target;
        }
    };
    match op {
        Op::VecPop { dest, updated, .. }
        | Op::VecRemove { dest, updated, .. }
        | Op::MapRemove { dest, updated, .. } => {
            r(dest);
            r(updated);
        }
        Op::Const { dest, .. }
        | Op::Array { dest, .. }
        | Op::Index { dest, .. }
        | Op::WithIndex { dest, .. }
        | Op::Slice { dest, .. }
        | Op::Len { dest, .. }
        | Op::TextConcat { dest, .. }
        | Op::TextClone { dest, .. }
        | Op::TextSplice { dest, .. }
        | Op::TextTruncate { dest, .. }
        | Op::TextQuery { dest, .. }
        | Op::Clone { dest, .. }
        | Op::VecNew { dest, .. }
        | Op::MapNew { dest }
        | Op::MapPut { dest, .. }
        | Op::MapGet { dest, .. }
        | Op::BinaryNew { dest }
        | Op::BinaryPush { dest, .. }
        | Op::BinaryConcat { dest, .. }
        | Op::VecFrom { dest, .. }
        | Op::VecPush { dest, .. }
        | Op::VecInsert { dest, .. }
        | Op::VecReserve { dest, .. }
        | Op::VecClear { dest, .. }
        | Op::VecClone { dest, .. }
        | Op::VecExtend { dest, .. }
        | Op::VecTruncate { dest, .. }
        | Op::VecReverse { dest, .. }
        | Op::VecSwap { dest, .. }
        | Op::Capacity { dest, .. }
        | Op::Record { dest, .. }
        | Op::Field { dest, .. }
        | Op::WithField { dest, .. }
        | Op::Make { dest, .. }
        | Op::Test { dest, .. }
        | Op::Extract { dest, .. }
        | Op::Equal { dest, .. }
        | Op::Binary { dest, .. }
        | Op::Unary { dest, .. }
        | Op::Call { dest, .. }
        | Op::Phi { dest, .. } => r(dest),
        Op::CallUnit { .. } => {}
    }
}

const MAX_BITSET_WORD_WORK: usize = 16_777_216;

fn compute_liveness_bitset(f: &Function) -> Option<Vec<DenseRegSet>> {
    compute_liveness_full_bitset(f).map(|(_, live_out, _)| live_out)
}

fn compute_liveness_full_bitset(
    f: &Function,
) -> Option<(Vec<DenseRegSet>, Vec<DenseRegSet>, Vec<DenseRegSet>)> {
    let n = f.blocks.len();
    let nregs = f.kinds.len();
    let words = nregs.div_ceil(64);
    if n.saturating_mul(words) > MAX_BITSET_WORD_WORK {
        return None;
    }
    let mut live_in = vec![DenseRegSet::new(nregs); n];
    let mut live_out = vec![DenseRegSet::new(nregs); n];
    let mut block_use = vec![DenseRegSet::new(nregs); n];
    let mut block_def = vec![DenseRegSet::new(nregs); n];
    let mut successors = vec![Vec::new(); n];
    let mut predecessors = vec![Vec::new(); n];
    let mut edge_uses = vec![DenseRegSet::new(nregs); n];

    for (idx, block) in f.blocks.iter().enumerate() {
        for op in &block.operations {
            if let Op::Phi { dest, sources } = op {
                block_def[idx].insert(*dest);
                for (pred, reg) in sources {
                    edge_uses.get_mut(pred.0)?.insert(*reg);
                }
                continue;
            }
            for u in nested::operand_iter(op) {
                if !block_def[idx].contains(u) {
                    block_use[idx].insert(u);
                }
            }
            for d in nested::defined_register_iter(op) {
                block_def[idx].insert(d);
            }
        }
        if let Some(exit) = &block.exit {
            let mut uses = DenseRegSet::new(nregs);
            exit_uses_bitset(exit, &mut uses);
            block_use[idx].union_minus(&uses, &block_def[idx]);
            match exit {
                Exit::Jump(to) => successors[idx].push(to.0),
                Exit::Branch { yes, no, .. } => {
                    successors[idx].push(yes.0);
                    if no.0 != yes.0 {
                        successors[idx].push(no.0);
                    }
                }
                _ => {}
            }
            if let Some(ft) = block.fault_target {
                if !successors[idx].contains(&ft.0) {
                    successors[idx].push(ft.0);
                }
            }
            for &to in &successors[idx] {
                predecessors.get_mut(to)?.push(idx);
            }
        }
    }

    let mut queue: VecDeque<usize> = (0..n).rev().collect();
    let mut queued = vec![true; n];
    let mut word_work = 0usize;
    while let Some(idx) = queue.pop_front() {
        queued[idx] = false;
        word_work = word_work.saturating_add((successors[idx].len() + 2) * words.max(1));
        if word_work > MAX_BITSET_WORD_WORK {
            return None;
        }
        let mut out = edge_uses[idx].clone();
        for &to in &successors[idx] {
            out.union_with(&live_in[to]);
        }
        let mut entry = block_use[idx].clone();
        entry.union_minus(&out, &block_def[idx]);
        live_out[idx] = out;
        if entry != live_in[idx] {
            live_in[idx] = entry;
            for &pred in &predecessors[idx] {
                if !queued[pred] {
                    queued[pred] = true;
                    queue.push_back(pred);
                }
            }
        }
    }
    Some((live_in, live_out, edge_uses))
}

pub(crate) fn remap_op_operands(op: &mut Op, map: &HashMap<Reg, Reg>) {
    let r = |reg: &mut Reg| {
        if let Some(&target) = map.get(reg) {
            *reg = target;
        }
    };
    match op {
        Op::Const { .. } | Op::MapNew { .. } | Op::BinaryNew { .. } => {}
        Op::Array { elements, .. } | Op::Record { fields: elements, .. } => {
            for e in elements {
                r(e);
            }
        }
        Op::Index { source, index, .. } | Op::VecRemove { source, index, .. } => {
            r(source);
            r(index);
        }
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
            r(source);
            r(index);
            r(value);
        }
        Op::Slice {
            source, start, end, ..
        } => {
            r(source);
            r(start);
            r(end);
        }
        Op::Len { source, .. }
        | Op::Capacity { source, .. }
        | Op::TextClone { source, .. }
        | Op::Clone { source, .. }
        | Op::VecFrom { source, .. }
        | Op::VecClear { source, .. }
        | Op::VecClone { source, .. }
        | Op::VecReverse { source, .. }
        | Op::VecPop { source, .. }
        | Op::Field { source, .. }
        | Op::Test { source, .. }
        | Op::Extract { source, .. } => r(source),
        Op::TextConcat { left, right, .. }
        | Op::BinaryConcat { left, right, .. }
        | Op::Equal { left, right, .. }
        | Op::Binary { left, right, .. } => {
            r(left);
            r(right);
        }
        Op::TextSplice {
            source,
            start,
            end,
            replacement,
            ..
        } => {
            r(source);
            r(start);
            r(end);
            r(replacement);
        }
        Op::TextTruncate { source, length, .. } | Op::VecTruncate { source, length, .. } => {
            r(source);
            r(length);
        }
        Op::TextQuery { source, needle, .. } => {
            r(source);
            r(needle);
        }
        Op::MapPut {
            source, key, value, ..
        } => {
            r(source);
            r(key);
            r(value);
        }
        Op::MapGet { source, key, .. } | Op::MapRemove { source, key, .. } => {
            r(source);
            r(key);
        }
        Op::BinaryPush { source, value, .. }
        | Op::VecPush { source, value, .. }
        | Op::WithField { source, value, .. } => {
            r(source);
            r(value);
        }
        Op::VecNew { capacity, .. } => r(capacity),
        Op::VecReserve {
            source, additional, ..
        } => {
            r(source);
            r(additional);
        }
        Op::VecExtend { source, other, .. } => {
            r(source);
            r(other);
        }
        Op::VecSwap {
            source,
            left,
            right,
            ..
        } => {
            r(source);
            r(left);
            r(right);
        }
        Op::Make { payload, .. } => {
            if let Some(p) = payload {
                r(p);
            }
        }
        Op::Unary { value, .. } => r(value),
        Op::Call { args, .. } | Op::CallUnit { args, .. } => {
            for a in args {
                r(a);
            }
        }
        Op::Phi { sources, .. } => {
            for (_, reg) in sources {
                r(reg);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::nested::{BasicBlock, Signature};
    use crate::sum_layout::ValueShape;

    #[test]
    fn elides_last_use_clone_and_preserves_live_clone() {
        let vec_shape = ValueShape::Vector(Box::new(ValueShape::I64));

        // Case 1: source Reg(0) is still live after VecClone -> MUST preserve clone.
        let mut live_fn = Function {
            name: "keep_clone".into(),
            signature: Signature {
                parameters: vec![vec_shape.clone()],
                result: Some(ValueShape::U64),
            },
            parameters: vec![Reg(0)],
            kinds: vec![
                vec_shape.clone(),
                vec_shape.clone(),
                ValueShape::U64,
                ValueShape::U64,
                ValueShape::U64,
            ],
            blocks: vec![BasicBlock {
                operations: vec![
                    Op::VecClone {
                        dest: Reg(1),
                        source: Reg(0),
                    },
                    Op::Len {
                        dest: Reg(2),
                        source: Reg(1),
                    },
                    Op::Len {
                        dest: Reg(3),
                        source: Reg(0),
                    },
                    Op::Binary {
                        dest: Reg(4),
                        op: nested::Binary::Add,
                        left: Reg(2),
                        right: Reg(3),
                    },
                ],
                exit: Some(Exit::Return(Reg(4))), fault_target: None,
            }],
            captures: vec![],
            recoverable: false,
            file: None,
            locations: vec![],const_tables:Vec::new(),borrowed_params:Vec::new(),
        };
        let mut st = CloneElisionStats::default();
        elide_function(&mut live_fn, &mut st);
        assert_eq!(st.total(), 0, "must preserve clone when source is still live");

        // Case 2: source Reg(0) is dead after VecClone -> MUST elide clone and remap Reg(1) -> Reg(0).
        let mut dead_fn = Function {
            name: "elide_clone".into(),
            signature: Signature {
                parameters: vec![vec_shape.clone()],
                result: Some(ValueShape::U64),
            },
            parameters: vec![Reg(0)],
            kinds: vec![vec_shape.clone(), vec_shape, ValueShape::U64],
            blocks: vec![BasicBlock {
                operations: vec![
                    Op::VecClone {
                        dest: Reg(1),
                        source: Reg(0),
                    },
                    Op::Len {
                        dest: Reg(2),
                        source: Reg(1),
                    },
                ],
                exit: Some(Exit::Return(Reg(2))), fault_target: None,
            }],
            captures: vec![],
            recoverable: false,
            file: None,
            locations: vec![],const_tables:Vec::new(),borrowed_params:Vec::new(),
        };
        elide_function(&mut dead_fn, &mut st);
        assert_eq!(st.vec_clones_elided, 1, "must elide last-use VecClone");
        assert_eq!(dead_fn.blocks[0].operations.len(), 1);
        assert_eq!(
            dead_fn.blocks[0].operations[0],
            Op::Len {
                dest: Reg(1),
                source: Reg(0),
            }
        );
    }

    #[test]
    fn elides_last_use_text_clone_and_generic_clone() {
        let mut st = CloneElisionStats::default();
        let mut text_fn = Function {
            name: "elide_text_clone".into(),
            signature: Signature {
                parameters: vec![ValueShape::Text],
                result: Some(ValueShape::Text),
            },
            parameters: vec![Reg(0)],
            kinds: vec![ValueShape::Text, ValueShape::Text],
            blocks: vec![BasicBlock {
                operations: vec![Op::TextClone {
                    dest: Reg(1),
                    source: Reg(0),
                }],
                exit: Some(Exit::Return(Reg(1))), fault_target: None,
            }],
            captures: vec![],
            recoverable: false,
            file: None,
            locations: vec![],
            const_tables: Vec::new(), borrowed_params: Vec::new(),
        };
        elide_function(&mut text_fn, &mut st);
        assert_eq!(st.text_clones_elided, 1);
        assert!(text_fn.blocks[0].operations.is_empty());
        assert_eq!(text_fn.blocks[0].exit, Some(Exit::Return(Reg(0))));

        let map_shape = ValueShape::Map(Box::new(ValueShape::I64));
        let mut map_fn = Function {
            name: "elide_generic_clone".into(),
            signature: Signature {
                parameters: vec![map_shape.clone()],
                result: Some(map_shape.clone()),
            },
            parameters: vec![Reg(0)],
            kinds: vec![map_shape.clone(), map_shape],
            blocks: vec![BasicBlock {
                operations: vec![Op::Clone {
                    dest: Reg(1),
                    source: Reg(0),
                }],
                exit: Some(Exit::Return(Reg(1))), fault_target: None,
            }],
            captures: vec![],
            recoverable: false,
            file: None,
            locations: vec![],
            const_tables: Vec::new(), borrowed_params: Vec::new(),
        };
        elide_function(&mut map_fn, &mut st);
        assert_eq!(st.clones_elided, 1);
        assert!(map_fn.blocks[0].operations.is_empty());
        assert_eq!(map_fn.blocks[0].exit, Some(Exit::Return(Reg(0))));
    }

    #[test]
    fn preserves_clone_when_source_is_loop_live_in() {
        // Block 0 -> Block 1 (loop): clones Reg(0) into Reg(1), then branches back to Block 1.
        // Because Reg(0) is live across the loop back-edge, VecClone MUST NOT be elided.
        let vec_shape = ValueShape::Vector(Box::new(ValueShape::U64));
        let mut loop_fn = Function {
            name: "loop_live_clone".into(),
            signature: Signature {
                parameters: vec![vec_shape.clone(), ValueShape::Bool],
                result: Some(ValueShape::U64),
            },
            parameters: vec![Reg(0), Reg(1)],
            kinds: vec![vec_shape.clone(), ValueShape::Bool, vec_shape, ValueShape::U64],
            blocks: vec![
                BasicBlock {
                    operations: vec![],
                    exit: Some(Exit::Jump(nested::Block(1))), fault_target: None,
                },
                BasicBlock {
                    operations: vec![
                        Op::VecClone {
                            dest: Reg(2),
                            source: Reg(0),
                        },
                        Op::Len {
                            dest: Reg(3),
                            source: Reg(2),
                        },
                    ],
                    exit: Some(Exit::Branch {
                        condition: Reg(1),
                        yes: nested::Block(1),
                        no: nested::Block(2),
                    }), fault_target: None,
                },
                BasicBlock {
                    operations: vec![],
                    exit: Some(Exit::Return(Reg(3))), fault_target: None,
                },
            ],
            captures: vec![],
            recoverable: false,
            file: None,
            locations: vec![],
            const_tables: Vec::new(), borrowed_params: Vec::new(),
        };
        let mut st = CloneElisionStats::default();
        elide_function(&mut loop_fn, &mut st);
        assert_eq!(st.total(), 0, "loop live-in source must prevent clone elision");
    }

    #[test]
    fn preserves_clone_when_source_used_in_phi_edge() {
        // Block 0 clones Reg(0) into Reg(2), branches to Block 1 (uses Reg(2)) or Block 2 (passes Reg(0) into Phi).
        let vec_shape = ValueShape::Vector(Box::new(ValueShape::U64));
        let mut phi_fn = Function {
            name: "phi_live_clone".into(),
            signature: Signature {
                parameters: vec![vec_shape.clone(), ValueShape::Bool],
                result: Some(vec_shape.clone()),
            },
            parameters: vec![Reg(0), Reg(1)],
            kinds: vec![vec_shape.clone(), ValueShape::Bool, vec_shape.clone(), vec_shape],
            blocks: vec![
                BasicBlock {
                    operations: vec![Op::VecClone {
                        dest: Reg(2),
                        source: Reg(0),
                    }],
                    exit: Some(Exit::Branch {
                        condition: Reg(1),
                        yes: nested::Block(1),
                        no: nested::Block(2),
                    }), fault_target: None,
                },
                BasicBlock {
                    operations: vec![],
                    exit: Some(Exit::Jump(nested::Block(3))), fault_target: None,
                },
                BasicBlock {
                    operations: vec![],
                    exit: Some(Exit::Jump(nested::Block(3))), fault_target: None,
                },
                BasicBlock {
                    operations: vec![Op::Phi {
                        dest: Reg(3),
                        sources: vec![(nested::Block(1), Reg(2)), (nested::Block(2), Reg(0))],
                    }],
                    exit: Some(Exit::Return(Reg(3))), fault_target: None,
                },
            ],
            captures: vec![],
            recoverable: false,
            file: None,
            locations: vec![],
            const_tables: Vec::new(), borrowed_params: Vec::new(),
        };
        let mut st = CloneElisionStats::default();
        elide_function(&mut phi_fn, &mut st);
        assert_eq!(st.total(), 0, "Phi incoming edge using source must preserve clone");
    }

    #[test]
    fn elides_chained_last_use_clones_in_single_pass() {
        let mut chain_fn = Function {
            name: "chained_clone".into(),
            signature: Signature {
                parameters: vec![ValueShape::Text],
                result: Some(ValueShape::Text),
            },
            parameters: vec![Reg(0)],
            kinds: vec![ValueShape::Text, ValueShape::Text, ValueShape::Text],
            blocks: vec![BasicBlock {
                operations: vec![
                    Op::TextClone { dest: Reg(1), source: Reg(0) },
                    Op::TextClone { dest: Reg(2), source: Reg(1) },
                ],
                exit: Some(Exit::Return(Reg(2))), fault_target: None,
            }],
            captures: vec![],
            recoverable: false,
            file: None,
            locations: vec![],
            const_tables: Vec::new(), borrowed_params: Vec::new(),
        };
        let mut st = CloneElisionStats::default();
        elide_function(&mut chain_fn, &mut st);
        assert_eq!(st.text_clones_elided, 2);
        assert!(chain_fn.blocks[0].operations.is_empty());
        assert_eq!(chain_fn.blocks[0].exit, Some(Exit::Return(Reg(0))));
    }

    #[test]
    fn clone_elision_ab_switch_reduces_clones_and_preserves_semantics() {
        let vec_shape = ValueShape::Vector(Box::new(ValueShape::I64));
        let map_shape = ValueShape::Map(Box::new(ValueShape::I64));

        // Build two functions:
        // - f_elidable: has 1 elidable VecClone, 1 elidable TextClone, 1 elidable generic Clone,
        //   and 1 live VecClone (source Reg(0) is still read after the clone).
        // - f_live_only: has 1 live TextClone that MUST be preserved.
        let baseline = vec![
            Function {
                name: "f_mixed".into(),
                signature: Signature {
                    parameters: vec![vec_shape.clone(), ValueShape::Text, map_shape.clone()],
                    result: Some(ValueShape::U64),
                },
                parameters: vec![Reg(0), Reg(1), Reg(2)],
                kinds: vec![
                    vec_shape.clone(), // 0: live vec param
                    ValueShape::Text,  // 1: dead-after-clone text param
                    map_shape.clone(), // 2: dead-after-clone map param
                    vec_shape.clone(), // 3: live clone of 0
                    vec_shape.clone(), // 4: last-use clone of 3
                    ValueShape::Text,  // 5: last-use clone of 1
                    map_shape.clone(), // 6: last-use clone of 2
                    ValueShape::U64,   // 7
                    ValueShape::U64,   // 8
                    ValueShape::U64,   // 9
                    ValueShape::U64,   // 10
                    ValueShape::U64,   // 11
                    ValueShape::U64,   // 12
                ],
                blocks: vec![BasicBlock {
                    operations: vec![
                        Op::VecClone { dest: Reg(3), source: Reg(0) },
                        Op::VecClone { dest: Reg(4), source: Reg(3) },
                        Op::TextClone { dest: Reg(5), source: Reg(1) },
                        Op::Clone { dest: Reg(6), source: Reg(2) },
                        Op::Len { dest: Reg(7), source: Reg(0) },
                        Op::Len { dest: Reg(8), source: Reg(4) },
                        Op::Len { dest: Reg(9), source: Reg(5) },
                        Op::Len { dest: Reg(10), source: Reg(6) },
                        Op::Binary { dest: Reg(11), op: nested::Binary::Add, left: Reg(7), right: Reg(8) },
                        Op::Binary { dest: Reg(12), op: nested::Binary::Add, left: Reg(9), right: Reg(10) },
                    ],
                    exit: Some(Exit::Return(Reg(12))), fault_target: None,
                }],
                captures: vec![],
                recoverable: false,
                file: None,
                locations: vec![],
                const_tables: Vec::new(), borrowed_params: Vec::new(),
            },
            Function {
                name: "f_live_only".into(),
                signature: Signature {
                    parameters: vec![ValueShape::Text],
                    result: Some(ValueShape::U64),
                },
                parameters: vec![Reg(0)],
                kinds: vec![ValueShape::Text, ValueShape::Text, ValueShape::U64, ValueShape::U64, ValueShape::U64],
                blocks: vec![BasicBlock {
                    operations: vec![
                        Op::TextClone { dest: Reg(1), source: Reg(0) },
                        Op::Len { dest: Reg(2), source: Reg(0) },
                        Op::Len { dest: Reg(3), source: Reg(1) },
                        Op::Binary { dest: Reg(4), op: nested::Binary::Add, left: Reg(2), right: Reg(3) },
                    ],
                    exit: Some(Exit::Return(Reg(4))), fault_target: None,
                }],
                captures: vec![],
                recoverable: false,
                file: None,
                locations: vec![],
                const_tables: Vec::new(), borrowed_params: Vec::new(),
            },
        ];

        let count_clones = |fns: &[Function]| -> usize {
            fns.iter()
                .flat_map(|f| f.blocks.iter())
                .flat_map(|b| b.operations.iter())
                .filter(|op| matches!(op, Op::VecClone { .. } | Op::TextClone { .. } | Op::Clone { .. }))
                .count()
        };

        // A: Clone elision OFF via injectable switch
        let before_clones = count_clones(&baseline);
        assert_eq!(before_clones, 5);
        let mut disabled = baseline.clone();
        let stats_off = elide_redundant_clones_with_switch(&mut disabled, false);
        assert_eq!(stats_off.total(), 0);
        assert_eq!(count_clones(&disabled), before_clones);
        assert_eq!(disabled[0].blocks[0].operations, baseline[0].blocks[0].operations);

        // B: Clone elision ON via injectable switch
        let mut optimized = baseline.clone();
        let stats_on = elide_redundant_clones_with_switch(&mut optimized, true);
        let after_clones = count_clones(&optimized);
        assert_eq!(stats_on.vec_clones_elided, 1);
        assert_eq!(stats_on.text_clones_elided, 1);
        assert_eq!(stats_on.clones_elided, 1);
        assert_eq!(stats_on.total(), 3);
        assert_eq!(after_clones, before_clones - 3);
        // Both live clones must survive (1 in f_mixed, 1 in f_live_only).
        assert_eq!(after_clones, 2);

        // Verify every elided clone's downstream register uses were rewritten to its source register:
        // Reg(4)->Reg(3), Reg(5)->Reg(1), Reg(6)->Reg(2), while live Reg(3) clone of Reg(0) remains.
        let ops = &optimized[0].blocks[0].operations;
        assert!(ops.contains(&Op::VecClone { dest: Reg(3), source: Reg(0) }));
        assert!(ops.contains(&Op::Len { dest: Reg(4), source: Reg(0) }));
        assert!(ops.contains(&Op::Len { dest: Reg(5), source: Reg(3) }));
        assert!(ops.contains(&Op::Len { dest: Reg(6), source: Reg(1) }));
        assert!(ops.contains(&Op::Len { dest: Reg(7), source: Reg(2) }));
        assert_eq!(optimized[0].blocks[0].exit, Some(Exit::Return(Reg(9))));

        // Second pass must be strictly idempotent.
        let stats_second = elide_redundant_clones_with_switch(&mut optimized, true);
        assert_eq!(stats_second.total(), 0);
    }


    #[test]
    fn readonly_borrow_clone_elision_handles_jump_chain_and_rejects_prior_mutation() {
        let map_shape = ValueShape::Map(Box::new(ValueShape::Struct {
            name: "Entry".into(),
            fields: vec![
                ("key".into(), ValueShape::HeapText),
                ("value".into(), ValueShape::U64),
            ],
        }));
        let opt_u64 = ValueShape::Option(Box::new(ValueShape::U64));

        // 1. Inlined `maps:get_or(clone(m), clone(k), 0)` Jump-chain pattern followed by `maps:put(m, k, 1)`:
        // B0: r2 = Clone(r0), r3 = TextClone(r1), Jump(B1)
        // B1: r4 = MapGet(r2, r3) [Option<u64>], r5 = Test(r4, Some), Branch(r5, B2, B3)
        // B2: r6 = Extract(r4, Some), Jump(B4)
        // B3: r7 = Const(0), Jump(B4)
        // B4: r8 = Phi((B2, r6), (B3, r7)), r9 = MapPut(r0, r1, r8), Return(r9)
        let mut jump_fn = Function {
            name: "inlined_get_or_then_put".into(),
            signature: Signature {
                parameters: vec![map_shape.clone(), ValueShape::HeapText],
                result: Some(map_shape.clone()),
            },
            parameters: vec![Reg(0), Reg(1)],
            kinds: vec![
                map_shape.clone(),      // 0: m
                ValueShape::HeapText,   // 1: k
                map_shape.clone(),      // 2: clone(m)
                ValueShape::HeapText,   // 3: clone(k)
                opt_u64.clone(),        // 4: opt
                ValueShape::Bool,       // 5: cond
                ValueShape::U64,        // 6: v
                ValueShape::U64,        // 7: 0
                ValueShape::U64,        // 8: phi
                map_shape.clone(),      // 9: updated map
            ],
            blocks: vec![
                BasicBlock {
                    operations: vec![
                        Op::Clone { dest: Reg(2), source: Reg(0) },
                        Op::TextClone { dest: Reg(3), source: Reg(1) },
                    ],
                    exit: Some(Exit::Jump(nested::Block(1))), fault_target: None,
                },
                BasicBlock {
                    operations: vec![
                        Op::MapGet { dest: Reg(4), source: Reg(2), key: Reg(3) },
                        Op::Test { dest: Reg(5), source: Reg(4), variant: crate::sum_layout::SumVariant::Some },
                    ],
                    exit: Some(Exit::Branch {
                        condition: Reg(5),
                        yes: nested::Block(2),
                        no: nested::Block(3),
                    }), fault_target: None,
                },
                BasicBlock {
                    operations: vec![Op::Extract {
                        dest: Reg(6),
                        source: Reg(4),
                        variant: crate::sum_layout::SumVariant::Some,
                    }],
                    exit: Some(Exit::Jump(nested::Block(4))), fault_target: None,
                },
                BasicBlock {
                    operations: vec![Op::Const {
                        dest: Reg(7),
                        value: crate::sum_layout::Value::U64(0),
                    }],
                    exit: Some(Exit::Jump(nested::Block(4))), fault_target: None,
                },
                BasicBlock {
                    operations: vec![
                        Op::Phi {
                            dest: Reg(8),
                            sources: vec![(nested::Block(2), Reg(6)), (nested::Block(3), Reg(7))],
                        },
                        Op::MapPut {
                            dest: Reg(9),
                            source: Reg(0),
                            key: Reg(1),
                            value: Reg(8),
                        },
                    ],
                    exit: Some(Exit::Return(Reg(9))), fault_target: None,
                },
            ],
            captures: vec![],
            recoverable: false,
            file: None,
            locations: vec![],
            const_tables: Vec::new(),
            borrowed_params: Vec::new(),
        };

        let stats = elide_readonly_borrow_clones_with_switch(std::slice::from_mut(&mut jump_fn), true);
        assert_eq!(stats.clones_elided, 1);
        assert_eq!(stats.text_clones_elided, 1);
        assert!(jump_fn.blocks[0].operations.is_empty());

        // 2. Mutation BEFORE read must NOT elide clone:
        // r2 = Clone(r0); r3 = Const(9); r4 = MapPut(r0, r1, r3); r5 = MapGet(r2, r1);
        let mut mut_before_read = Function {
            name: "mut_before_read".into(),
            signature: Signature {
                parameters: vec![map_shape.clone(), ValueShape::HeapText],
                result: Some(opt_u64.clone()),
            },
            parameters: vec![Reg(0), Reg(1)],
            kinds: vec![
                map_shape.clone(),
                ValueShape::HeapText,
                map_shape.clone(),
                ValueShape::U64,
                map_shape.clone(),
                opt_u64.clone(),
            ],
            blocks: vec![BasicBlock {
                operations: vec![
                    Op::Clone { dest: Reg(2), source: Reg(0) },
                    Op::Const { dest: Reg(3), value: crate::sum_layout::Value::U64(9) },
                    Op::MapPut { dest: Reg(4), source: Reg(0), key: Reg(1), value: Reg(3) },
                    Op::MapGet { dest: Reg(5), source: Reg(2), key: Reg(1) },
                ],
                exit: Some(Exit::Return(Reg(5))), fault_target: None,
            }],
            captures: vec![],
            recoverable: false,
            file: None,
            locations: vec![],
            const_tables: Vec::new(),
            borrowed_params: Vec::new(),
        };
        let stats2 = elide_readonly_borrow_clones_with_switch(
            std::slice::from_mut(&mut mut_before_read),
            true,
        );
        assert_eq!(stats2.total(), 0, "must preserve clone when source is mutated before read");

        // 3. Mutation through a sibling Field projection sharing the same underlying handle
        //    BEFORE read must also NOT elide clone:
        // r2 = Field(r0, 0); r3 = Clone(r2); r4 = Field(r0, 0); r5 = Const(9);
        // r6 = MapPut(r4, r1, r5); r7 = MapGet(r3, r1);
        let holder_shape = ValueShape::Struct {
            name: "Holder".into(),
            fields: vec![("m".into(), map_shape.clone())],
        };
        let mut alias_mut_before_read = Function {
            name: "alias_mut_before_read".into(),
            signature: Signature {
                parameters: vec![holder_shape.clone(), ValueShape::HeapText],
                result: Some(opt_u64.clone()),
            },
            parameters: vec![Reg(0), Reg(1)],
            kinds: vec![
                holder_shape,
                ValueShape::HeapText,
                map_shape.clone(),
                map_shape.clone(),
                map_shape.clone(),
                ValueShape::U64,
                map_shape,
                opt_u64,
            ],
            blocks: vec![BasicBlock {
                operations: vec![
                    Op::Field { dest: Reg(2), source: Reg(0), index: 0 },
                    Op::Clone { dest: Reg(3), source: Reg(2) },
                    Op::Field { dest: Reg(4), source: Reg(0), index: 0 },
                    Op::Const { dest: Reg(5), value: crate::sum_layout::Value::U64(9) },
                    Op::MapPut { dest: Reg(6), source: Reg(4), key: Reg(1), value: Reg(5) },
                    Op::MapGet { dest: Reg(7), source: Reg(3), key: Reg(1) },
                ],
                exit: Some(Exit::Return(Reg(7))), fault_target: None,
            }],
            captures: vec![],
            recoverable: false,
            file: None,
            locations: vec![],
            const_tables: Vec::new(),
            borrowed_params: Vec::new(),
        };
        let stats3 = elide_readonly_borrow_clones_with_switch(
            std::slice::from_mut(&mut alias_mut_before_read),
            true,
        );
        assert_eq!(
            stats3.total(),
            0,
            "must preserve clone when sibling projection sharing handle is mutated before read"
        );

        // 4. Snapshot clone before moving `source` into a non-trivial loop `Op::Phi` accumulator
        //    (e.g. `original = clone(left)` followed by `while { swap(left, right); vec_push(left, x) }; len(original)`)
        //    must NOT be elided, and must emit zero `borrow_shadow` diagnostics.
        let vec_str = ValueShape::Vector(Box::new(ValueShape::HeapText));
        let mut loop_phi_move = Function {
            name: "loop_phi_move".into(),
            signature: Signature {
                parameters: vec![vec_str.clone(), vec_str.clone(), ValueShape::Bool],
                result: Some(ValueShape::U64),
            },
            parameters: vec![Reg(0), Reg(1), Reg(2)],
            kinds: vec![
                vec_str.clone(),
                vec_str.clone(),
                ValueShape::Bool,
                vec_str.clone(),
                vec_str.clone(),
                vec_str.clone(),
                vec_str,
                ValueShape::HeapText,
                ValueShape::U64,
            ],
            blocks: vec![
                BasicBlock {
                    operations: vec![Op::VecClone {
                        dest: Reg(3),
                        source: Reg(0),
                    }],
                    exit: Some(Exit::Jump(nested::Block(1))), fault_target: None,
                },
                BasicBlock {
                    operations: vec![
                        Op::Phi {
                            dest: Reg(4),
                            sources: vec![(nested::Block(0), Reg(0)), (nested::Block(2), Reg(5))],
                        },
                        Op::Phi {
                            dest: Reg(5),
                            sources: vec![(nested::Block(0), Reg(1)), (nested::Block(2), Reg(6))],
                        },
                    ],
                    exit: Some(Exit::Branch {
                        condition: Reg(2),
                        yes: nested::Block(2),
                        no: nested::Block(3),
                    }), fault_target: None,
                },
                BasicBlock {
                    operations: vec![
                        Op::Const {
                            dest: Reg(7),
                            value: crate::sum_layout::Value::Text("z".into()),
                        },
                        Op::VecPush {
                            dest: Reg(6),
                            source: Reg(4),
                            value: Reg(7),
                        },
                    ],
                    exit: Some(Exit::Jump(nested::Block(1))), fault_target: None,
                },
                BasicBlock {
                    operations: vec![Op::Len {
                        dest: Reg(8),
                        source: Reg(3),
                    }],
                    exit: Some(Exit::Return(Reg(8))), fault_target: None,
                },
            ],
            captures: vec![],
            recoverable: false,
            file: None,
            locations: vec![],
            const_tables: Vec::new(),
            borrowed_params: Vec::new(),
        };
        let stats4 = elide_readonly_borrow_clones_with_switch(
            std::slice::from_mut(&mut loop_phi_move),
            true,
        );
        assert_eq!(
            stats4.total(),
            0,
            "must preserve snapshot clone when source moves into a non-trivial loop Phi"
        );
        let diags = crate::borrow_shadow::check_function(&loop_phi_move);
        assert!(diags.is_empty(), "expected zero shadow diagnostics, got {diags:?}");
    }
}
