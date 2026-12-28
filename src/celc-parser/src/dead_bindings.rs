//! Compile-time dead-binding & dead-construction elimination + opt-in `W_UNUSED_VAR` analysis.
//!
//! Runs strictly AFTER type, effect, and ownership validation succeed:
//! - Always-on dead construction elimination strips unread `Statement::Let` bindings
//!   (regardless of `_` prefix) and dead local reassignments:
//!   * Pure constructions (`Struct`, `Tuple`, `Enum`/`Option`/`Result`, `Vec`/`[...]`,
//!     `Map`/`#{...}`, constant `Binary`/`<<...>>`, `String`/interpolation/concat,
//!     `fn_ref` closures, comparisons, bitwise masks, field projections, literals)
//!     are deleted completely (zero MIR instructions, zero Arena allocations).
//!   * Dead wrappers around effectful or potentially trapping sub-expressions
//!     (`call()`, `send`, `await`, `?`, checked arithmetic/indexing) strip the dead
//!     outer construction and emit only the effectful sub-expressions in strict
//!     left-to-right evaluation order.
//! - Opt-in `--warn-unused` (`collect_unused_warnings`) inspects unread non-`_`-prefixed
//!   local bindings and suggests edit-distance-1 outer variables to catch typo-shadowed
//!   assignments (`cont = count + 1`).

use std::collections::HashSet;

use crate::{
    ComprehensionOutput, Expr, FunctionSpans, Item, MatchArm, Pattern, Program,
    Qualifier, SourceLoc, Statement, TypeDecl, actor_handler_span_key, list_patterns, narrow,
    unconditional_block,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnusedVarWarning {
    pub function: String,
    pub name: String,
    pub outer_typo_hint: Option<String>,
    pub location: Option<SourceLoc>,
    pub file: Option<String>,
}

impl UnusedVarWarning {
    pub fn message(&self) -> String {
        match &self.outer_typo_hint {
            Some(outer) => format!(
                "unused variable `{}` (did you mean outer variable `{outer}`? prefix with `_{}` if intentional)",
                self.name, self.name
            ),
            None => format!(
                "unused variable `{}` (prefix with `_{}` if intentional)",
                self.name, self.name
            ),
        }
    }
}

/// Damerau-Levenshtein distance == 1 check (insertion, deletion, substitution, or adjacent swap).
pub fn is_edit_distance_one(a: &str, b: &str) -> bool {
    if a == b {
        return false;
    }
    let ac: Vec<char> = a.chars().collect();
    let bc: Vec<char> = b.chars().collect();
    let (la, lb) = (ac.len(), bc.len());
    if la.abs_diff(lb) > 1 || la.min(lb) < 2 {
        return false;
    }
    if la == lb {
        let diffs: Vec<usize> = (0..la).filter(|&i| ac[i] != bc[i]).collect();
        return match diffs.as_slice() {
            [_] => true,
            [i, j] if *j == *i + 1 => ac[*i] == bc[*j] && ac[*j] == bc[*i],
            _ => false,
        };
    }
    let (short, long) = if la < lb { (&ac, &bc) } else { (&bc, &ac) };
    let (mut i, mut j, mut skipped) = (0usize, 0usize, false);
    while i < short.len() && j < long.len() {
        if short[i] == long[j] {
            i += 1;
            j += 1;
        } else if !skipped {
            skipped = true;
            j += 1;
        } else {
            return false;
        }
    }
    true
}

fn find_outer_typo(name: &str, outer_names: &[String]) -> Option<String> {
    for candidate in outer_names.iter().rev() {
        if !candidate.starts_with('_') && is_edit_distance_one(name, candidate) {
            return Some(candidate.clone());
        }
    }
    None
}

fn unwrap_groups(mut expr: &Expr) -> &Expr {
    while let Expr::Group(inner) = expr {
        expr = inner;
    }
    expr
}

fn const_i64(expr: &Expr) -> Option<i64> {
    match unwrap_groups(expr) {
        Expr::Integer(n) => Some(*n),
        Expr::Unary { operator, operand } if operator == "lit:i64" => const_i64(operand),
        Expr::Unary { operator, operand } if operator == "-" => const_i64(operand)?.checked_neg(),
        _ => None,
    }
}

fn const_byte_in_range(expr: &Expr) -> bool {
    match unwrap_groups(expr) {
        Expr::Integer(n) => (0..=255).contains(n),
        Expr::UnsignedInteger(n) => *n <= 255,
        Expr::Unary { operator, operand }
            if matches!(operator.as_str(), "lit:i64" | "lit:u64" | "lit:u8") =>
        {
            const_byte_in_range(operand)
        }
        _ => false,
    }
}

fn is_pure_builtin_call(name: &str, arity: usize, enum_owners: &HashSet<&str>) -> bool {
    if matches!(name, "Some" | "Ok" | "Err") && arity == 1 {
        return true;
    }
    if name == "None" && arity == 0 {
        return true;
    }
    if let Some((owner, _)) = name.rsplit_once("::") {
        if enum_owners.contains(owner) {
            return true;
        }
    }
    match name {
        "vec_new" | "map_new" | "binary_new" => arity == 0,
        "vec_from"
        | "vec_clone"
        | "str_clone"
        | "clone"
        | "to_string"
        | "__cel_codec_to_json"
        | "__cel_codec_to_term"
        | "len"
        | "str_len"
        | "vec_capacity"
        | "vec_is_empty"
        | "map_is_empty"
        | "str_is_empty"
        | crate::FIELD_INDEX_MARKER
        | list_patterns::MATCH_BIND
        | list_patterns::CASE_BIND
        | list_patterns::MATCH_SUBJECT
        | list_patterns::MATCH_SHAPE
        | list_patterns::VARIANT_PROBE => arity == 1,
        n if n.starts_with(list_patterns::PREFIX)
            || matches!(
                n,
                list_patterns::LINKED_BUILD
                    | list_patterns::LINKED_SKIP
                    | list_patterns::LINKED_SCAN
                    | list_patterns::LINKED_IS_CONS
                    | list_patterns::LINKED_HEAD
                    | list_patterns::LINKED_TAIL
            ) =>
        {
            true
        }
        "str_concat"
        | "binary_concat"
        | "map_get"
        | "map_at"
        | "map_has"
        | "str_eq"
        | "str_contains"
        | "str_starts_with"
        | "str_ends_with"
        | "str_find" => arity == 2,
        "__cel_format_values" | "fn_ref" => arity >= 1,
        _ => false,
    }
}

/// True iff `expr` has zero side effects AND cannot trap at runtime.
fn is_pure_trap_free(expr: &Expr, enum_owners: &HashSet<&str>) -> bool {
    match expr {
        Expr::Integer(_)
        | Expr::UnsignedInteger(_)
        | Expr::WideInteger(_)
        | Expr::Float(_)
        | Expr::Boolean(_)
        | Expr::Char(_)
        | Expr::Atom(_)
        | Expr::String(_)
        | Expr::Variable(_) => true,
        Expr::Group(inner)
        | Expr::Typed {
            expression: inner, ..
        }
        | Expr::Field { base: inner, .. } => is_pure_trap_free(inner, enum_owners),
        Expr::Record { fields, .. } => fields
            .iter()
            .all(|(_, v)| is_pure_trap_free(v, enum_owners)),
        Expr::Array(items) => items.iter().all(|v| is_pure_trap_free(v, enum_owners)),
        Expr::BinaryLiteral(items) => items.iter().all(const_byte_in_range),
        Expr::MapLiteral(entries) => entries.iter().all(|(k, v)| {
            is_pure_trap_free(k, enum_owners) && is_pure_trap_free(v, enum_owners)
        }),
        Expr::Unary { operator, operand } => match operator.as_str() {
            "!" | "bnot" | "&" => is_pure_trap_free(operand, enum_owners),
            "-" => const_i64(expr).is_some(),
            op => {
                (narrow::typed_int_literal_target(op).is_some()
                    || narrow::checked_cast_target(op).is_some()
                    || list_patterns::pack_word_endian(op).is_some()
                    || list_patterns::is_to_u64_bits(op))
                    && is_pure_trap_free(operand, enum_owners)
            }
        },
        Expr::Binary {
            operator,
            left,
            right,
        } => match operator.as_str() {
            "==" | "!=" | "=:=" | "=/=" | "<" | "<=" | ">" | ">=" | "&&" | "||" | "band"
            | "bor" | "bxor" => {
                is_pure_trap_free(left, enum_owners) && is_pure_trap_free(right, enum_owners)
            }
            "+" | "-" | "*" | "/" | "%" => {
                if let (Some(a), Some(b)) = (const_i64(left), const_i64(right)) {
                    match operator.as_str() {
                        "+" => a.checked_add(b).is_some(),
                        "-" => a.checked_sub(b).is_some(),
                        "*" => a.checked_mul(b).is_some(),
                        "/" => b != 0 && a.checked_div(b).is_some(),
                        "%" => b != 0 && a.checked_rem(b).is_some(),
                        _ => false,
                    }
                } else {
                    false
                }
            }
            _ => false,
        },
        Expr::Call { callee, arguments } => {
            let Expr::Variable(name) = unwrap_groups(callee) else {
                return false;
            };
            is_pure_builtin_call(name, arguments.len(), enum_owners)
                && arguments
                    .iter()
                    .all(|a| is_pure_trap_free(a, enum_owners))
        }
        Expr::Comprehension { output, qualifiers } => {
            qualifiers.iter().all(|q| match q {
                Qualifier::Generate { iterable, .. }
                | Qualifier::BinaryGenerate { iterable, .. }
                | Qualifier::MapGenerate { iterable, .. } => {
                    is_pure_trap_free(iterable, enum_owners)
                }
                Qualifier::Filter(c) => is_pure_trap_free(c, enum_owners),
            }) && match output {
                ComprehensionOutput::List(e) => is_pure_trap_free(e, enum_owners),
                ComprehensionOutput::Map { key, value } => {
                    is_pure_trap_free(key, enum_owners) && is_pure_trap_free(value, enum_owners)
                }
                ComprehensionOutput::Binary(es) => es.iter().all(const_byte_in_range),
            }
        }
        Expr::Case { scrutinee, arms } => {
            is_pure_trap_free(scrutinee, enum_owners)
                && arms.iter().all(|arm| {
                    arm.body.iter().all(|s| match s {
                        Statement::Let { value, .. } | Statement::Expr(value) => {
                            is_pure_trap_free(value, enum_owners)
                        }
                        _ => false,
                    })
                })
        }
        Expr::Index { .. } | Expr::Slice { .. } | Expr::Try(_) => false,
    }
}

/// Unwrap dead outer constructions and append only the effectful / potentially trapping
/// sub-expressions in strict left-to-right source evaluation order.
fn extract_effects(expr: &Expr, enum_owners: &HashSet<&str>, out: &mut Vec<Statement>) {
    if is_pure_trap_free(expr, enum_owners) {
        return;
    }
    match expr {
        Expr::Group(inner)
        | Expr::Typed {
            expression: inner, ..
        }
        | Expr::Field { base: inner, .. } => extract_effects(inner, enum_owners, out),
        Expr::Record { fields, .. } => {
            for (_, v) in fields {
                extract_effects(v, enum_owners, out);
            }
        }
        Expr::Array(items) => {
            for item in items {
                extract_effects(item, enum_owners, out);
            }
        }
        Expr::MapLiteral(entries) => {
            for (k, v) in entries {
                extract_effects(k, enum_owners, out);
                extract_effects(v, enum_owners, out);
            }
        }
        Expr::BinaryLiteral(items) => {
            if items.iter().all(const_byte_in_range) {
                return;
            }
            out.push(Statement::Expr(expr.clone()));
        }
        Expr::Unary { operator, operand }
            if matches!(operator.as_str(), "!" | "bnot" | "&")
                || narrow::typed_int_literal_target(operator).is_some()
                || narrow::checked_cast_target(operator).is_some()
                || list_patterns::pack_word_endian(operator).is_some()
                || list_patterns::is_to_u64_bits(operator) =>
        {
            extract_effects(operand, enum_owners, out);
        }
        Expr::Binary {
            operator,
            left,
            right,
        } if matches!(
            operator.as_str(),
            "==" | "!=" | "=:=" | "=/=" | "<" | "<=" | ">" | ">=" | "band" | "bor" | "bxor"
        ) =>
        {
            extract_effects(left, enum_owners, out);
            extract_effects(right, enum_owners, out);
        }
        Expr::Binary {
            operator,
            left,
            right,
        } if matches!(operator.as_str(), "&&" | "||") && is_pure_trap_free(right, enum_owners) => {
            // RHS is pure, so only LHS effects matter!
            extract_effects(left, enum_owners, out);
        }
        Expr::Call { callee, arguments } => {
            if let Expr::Variable(name) = unwrap_groups(callee) {
                if is_pure_builtin_call(name, arguments.len(), enum_owners) {
                    if name == "fn_ref" {
                        for arg in arguments.iter().skip(1) {
                            extract_effects(arg, enum_owners, out);
                        }
                    } else {
                        for arg in arguments {
                            extract_effects(arg, enum_owners, out);
                        }
                    }
                    return;
                }
            }
            out.push(Statement::Expr(expr.clone()));
        }
        Expr::Case { scrutinee, arms } => {
            if let Some(body) = unconditional_block(scrutinee, arms) {
                out.push(Statement::Block(body.to_vec()));
            } else {
                out.push(Statement::Match {
                    scrutinee: (**scrutinee).clone(),
                    arms: arms.clone(),
                });
            }
        }
        _ => out.push(Statement::Expr(expr.clone())),
    }
}

/// Collect all variable reads in `expr`.
/// Note: for plain assignment `x = rhs`, `x` on the LHS is a WRITE, not a read;
/// for field/index place updates `x.f = rhs` or `x[i] = rhs` or compound `x += rhs`, `x` IS read!
fn add_expr_reads(expr: &Expr, live: &mut HashSet<String>) {
    match expr {
        Expr::Variable(name) => {
            if name != "_" && name != "None" && !name.contains("::") {
                live.insert(name.clone());
            }
        }
        Expr::Group(inner)
        | Expr::Typed {
            expression: inner, ..
        }
        | Expr::Field { base: inner, .. }
        | Expr::Unary { operand: inner, .. } => add_expr_reads(inner, live),
        Expr::Binary {
            operator,
            left,
            right,
        } => {
            if operator == "=" {
                if let Expr::Variable(_) = unwrap_groups(left) {
                    add_expr_reads(right, live);
                    return;
                }
            }
            add_expr_reads(left, live);
            add_expr_reads(right, live);
        }
        Expr::Index { base, index } => {
            add_expr_reads(base, live);
            add_expr_reads(index, live);
        }
        Expr::Slice { base, start, end } => {
            add_expr_reads(base, live);
            if let Some(s) = start {
                add_expr_reads(s, live);
            }
            if let Some(e) = end {
                add_expr_reads(e, live);
            }
        }
        Expr::Call { callee, arguments } => {
            if let Expr::Variable(fname) = unwrap_groups(callee) {
                if fname == "fn_ref" {
                    // First arg of `fn_ref` is a top-level function symbol, captures start at 1.
                    for arg in arguments.iter().skip(1) {
                        add_expr_reads(arg, live);
                    }
                    return;
                }
                // Callee itself is a function name, not a local variable, unless it is in `locals`,
                // and conservatively inserting `fname` does not hurt dead-Let detection except if a
                // local happens to share a function name — still safe to insert `fname` so closure
                // local calls `cb(x)` mark `cb` as live!
                live.insert(fname.clone());
            } else {
                add_expr_reads(callee, live);
            }
            for arg in arguments {
                add_expr_reads(arg, live);
            }
        }
        Expr::Record { fields, .. } => {
            for (_, v) in fields {
                add_expr_reads(v, live);
            }
        }
        Expr::Array(items) | Expr::BinaryLiteral(items) => {
            for item in items {
                add_expr_reads(item, live);
            }
        }
        Expr::MapLiteral(entries) => {
            for (k, v) in entries {
                add_expr_reads(k, live);
                add_expr_reads(v, live);
            }
        }
        Expr::Case { scrutinee, arms } => {
            let mut arms_live = HashSet::new();
            for arm in arms {
                let mut sub = compute_block_liveness(&arm.body, &HashSet::new(), None);
                if let Pattern::Variant {
                    binding: Some(b), ..
                } = &arm.pattern
                {
                    sub.remove(b);
                }
                arms_live.extend(sub);
            }
            live.extend(arms_live);
            add_expr_reads(scrutinee, live);
        }
        Expr::Try(t) => {
            let body_live = compute_block_liveness(&t.body, &HashSet::new(), None);
            live.extend(body_live);
            if let Some((scrut, matcher)) = &t.of_matcher {
                let mut sub = HashSet::new();
                add_expr_reads(matcher, &mut sub);
                sub.remove(scrut);
                live.extend(sub);
            }
            if let Some((scrut, _, matcher)) = &t.catch_matcher {
                let mut sub = HashSet::new();
                add_expr_reads(matcher, &mut sub);
                sub.remove(scrut);
                live.extend(sub);
            }
            let after_live = compute_block_liveness(&t.after_body, &HashSet::new(), None);
            live.extend(after_live);
        }
        Expr::Comprehension { output, qualifiers } => {
            let mut comp_live = HashSet::new();
            match output {
                ComprehensionOutput::List(e) => add_expr_reads(e, &mut comp_live),
                ComprehensionOutput::Map { key, value } => {
                    add_expr_reads(key, &mut comp_live);
                    add_expr_reads(value, &mut comp_live);
                }
                ComprehensionOutput::Binary(es) => {
                    for e in es {
                        add_expr_reads(e, &mut comp_live);
                    }
                }
            }
            for q in qualifiers.iter().rev() {
                match q {
                    Qualifier::Generate { name, iterable }
                    | Qualifier::BinaryGenerate { name, iterable } => {
                        comp_live.remove(name);
                        add_expr_reads(iterable, &mut comp_live);
                    }
                    Qualifier::MapGenerate {
                        key,
                        value,
                        iterable,
                    } => {
                        comp_live.remove(key);
                        comp_live.remove(value);
                        add_expr_reads(iterable, &mut comp_live);
                    }
                    Qualifier::Filter(c) => add_expr_reads(c, &mut comp_live),
                }
            }
            live.extend(comp_live);
        }
        _ => {}
    }
}

#[derive(Clone, Copy)]
struct LoopLive<'a> {
    break_out: &'a HashSet<String>,
    continue_out: &'a HashSet<String>,
    return_keep: &'a HashSet<String>,
}

fn compute_block_liveness(
    stmts: &[Statement],
    live_out: &HashSet<String>,
    loop_ctx: Option<LoopLive<'_>>,
) -> HashSet<String> {
    let mut live = live_out.clone();
    for stmt in stmts.iter().rev() {
        match stmt {
            Statement::Let { name, value, .. } => {
                live.remove(name);
                add_expr_reads(value, &mut live);
            }
            Statement::Expr(Expr::Binary {
                operator,
                left,
                right,
            }) if operator == "=" && matches!(unwrap_groups(left), Expr::Variable(_)) => {
                let Expr::Variable(target) = unwrap_groups(left) else {
                    unreachable!()
                };
                if target != "state" {
                    live.remove(target);
                }
                add_expr_reads(right, &mut live);
            }
            Statement::Expr(expr) => add_expr_reads(expr, &mut live),
            Statement::Return(expr) => {
                live = loop_ctx
                    .map(|c| c.return_keep.clone())
                    .unwrap_or_default();
                if let Some(e) = expr {
                    add_expr_reads(e, &mut live);
                }
            }
            Statement::Break => {
                if let Some(ctx) = loop_ctx {
                    live = ctx.break_out.clone();
                }
            }
            Statement::Continue => {
                if let Some(ctx) = loop_ctx {
                    live = ctx.continue_out.clone();
                }
            }
            Statement::Block(inner) => {
                live = compute_block_liveness(inner, &live, loop_ctx);
            }
            Statement::If {
                condition,
                then_body,
                else_body,
            } => {
                let mut joined = compute_block_liveness(then_body, &live, loop_ctx);
                joined.extend(compute_block_liveness(else_body, &live, loop_ctx));
                add_expr_reads(condition, &mut joined);
                live = joined;
            }
            Statement::Match { scrutinee, arms } => {
                let mut joined = HashSet::new();
                for arm in arms {
                    let mut sub = compute_block_liveness(&arm.body, &live, loop_ctx);
                    if let Pattern::Variant {
                        binding: Some(b), ..
                    } = &arm.pattern
                    {
                        sub.remove(b);
                    }
                    joined.extend(sub);
                }
                add_expr_reads(scrutinee, &mut joined);
                live = joined;
            }
            Statement::While { condition, body } => {
                let return_keep = loop_ctx.map_or_else(HashSet::new, |c| c.return_keep.clone());
                let header_live = solve_while_liveness(condition, body, &live, &return_keep);
                live = header_live;
            }
            Statement::For {
                name,
                iterable,
                body,
            } => {
                let return_keep = loop_ctx.map_or_else(HashSet::new, |c| c.return_keep.clone());
                let mut header_live = solve_for_liveness(name, body, &live, &return_keep);
                add_expr_reads(iterable, &mut header_live);
                live = header_live;
            }
        }
    }
    live
}

fn solve_while_liveness(
    condition: &Expr,
    body: &[Statement],
    after_loop: &HashSet<String>,
    return_keep: &HashSet<String>,
) -> HashSet<String> {
    let mut header = after_loop.clone();
    add_expr_reads(condition, &mut header);
    loop {
        let ctx = LoopLive {
            break_out: after_loop,
            continue_out: &header,
            return_keep,
        };
        let body_in = compute_block_liveness(body, &header, Some(ctx));
        let before = header.len();
        header.extend(body_in);
        add_expr_reads(condition, &mut header);
        if header.len() == before {
            return header;
        }
    }
}

fn solve_for_liveness(
    loop_var: &str,
    body: &[Statement],
    after_loop: &HashSet<String>,
    return_keep: &HashSet<String>,
) -> HashSet<String> {
    let mut header = after_loop.clone();
    loop {
        let ctx = LoopLive {
            break_out: after_loop,
            continue_out: &header,
            return_keep,
        };
        let mut body_in = compute_block_liveness(body, &header, Some(ctx));
        body_in.remove(loop_var);
        let before = header.len();
        header.extend(body_in);
        if header.len() == before {
            return header;
        }
    }
}

struct Eliminator<'a> {
    enum_owners: HashSet<&'a str>,
    changed: bool,
}


fn expr_mentions_var(expr: &Expr, target: &str) -> bool {
    match expr {
        Expr::Variable(name) => name == target,
        Expr::Group(inner)
        | Expr::Typed {
            expression: inner, ..
        }
        | Expr::Field { base: inner, .. }
        | Expr::Unary { operand: inner, .. } => expr_mentions_var(inner, target),
        Expr::Binary { left, right, .. } => {
            expr_mentions_var(left, target) || expr_mentions_var(right, target)
        }
        Expr::Index { base, index } => {
            expr_mentions_var(base, target) || expr_mentions_var(index, target)
        }
        Expr::Slice { base, start, end } => {
            expr_mentions_var(base, target)
                || start.as_deref().is_some_and(|s| expr_mentions_var(s, target))
                || end.as_deref().is_some_and(|e| expr_mentions_var(e, target))
        }
        Expr::Call { callee, arguments } => {
            let callee_hit = if let Expr::Variable(fname) = unwrap_groups(callee) {
                fname != "fn_ref" && fname == target
            } else {
                expr_mentions_var(callee, target)
            };
            if callee_hit {
                return true;
            }
            let skip = usize::from(matches!(unwrap_groups(callee), Expr::Variable(f) if f == "fn_ref"));
            arguments.iter().skip(skip).any(|a| expr_mentions_var(a, target))
        }
        Expr::Record { fields, .. } => fields.iter().any(|(_, v)| expr_mentions_var(v, target)),
        Expr::Array(items) | Expr::BinaryLiteral(items) => {
            items.iter().any(|i| expr_mentions_var(i, target))
        }
        Expr::MapLiteral(entries) => entries
            .iter()
            .any(|(k, v)| expr_mentions_var(k, target) || expr_mentions_var(v, target)),
        Expr::Case { scrutinee, arms } => {
            expr_mentions_var(scrutinee, target)
                || arms.iter().any(|arm| {
                    let bound = matches!(
                        &arm.pattern,
                        Pattern::Variant {
                            binding: Some(b),
                            ..
                        } if b == target
                    );
                    !bound && stmts_mention_var(&arm.body, target)
                })
        }
        Expr::Try(t) => {
            stmts_mention_var(&t.body, target)
                || t.of_matcher
                    .as_ref()
                    .is_some_and(|(s, e)| s != target && expr_mentions_var(e, target))
                || t.catch_matcher
                    .as_ref()
                    .is_some_and(|(s, _, e)| s != target && expr_mentions_var(e, target))
                || stmts_mention_var(&t.after_body, target)
        }
        Expr::Comprehension { output, qualifiers } => {
            let mut shadowed = false;
            for q in qualifiers {
                match q {
                    Qualifier::Generate { name, iterable }
                    | Qualifier::BinaryGenerate { name, iterable } => {
                        if !shadowed && expr_mentions_var(iterable, target) {
                            return true;
                        }
                        if name == target {
                            shadowed = true;
                        }
                    }
                    Qualifier::MapGenerate {
                        key,
                        value,
                        iterable,
                    } => {
                        if !shadowed && expr_mentions_var(iterable, target) {
                            return true;
                        }
                        if key == target || value == target {
                            shadowed = true;
                        }
                    }
                    Qualifier::Filter(c) => {
                        if !shadowed && expr_mentions_var(c, target) {
                            return true;
                        }
                    }
                }
            }
            if shadowed {
                return false;
            }
            match output {
                ComprehensionOutput::List(e) => expr_mentions_var(e, target),
                ComprehensionOutput::Map { key, value } => {
                    expr_mentions_var(key, target) || expr_mentions_var(value, target)
                }
                ComprehensionOutput::Binary(es) => es.iter().any(|e| expr_mentions_var(e, target)),
            }
        }
        _ => false,
    }
}

fn stmts_mention_var(stmts: &[Statement], target: &str) -> bool {
    stmts.iter().any(|stmt| match stmt {
        Statement::Let { name, value, .. } => name == target || expr_mentions_var(value, target),
        Statement::Expr(e) | Statement::Return(Some(e)) => expr_mentions_var(e, target),
        Statement::Return(None) | Statement::Break | Statement::Continue => false,
        Statement::Block(inner) => stmts_mention_var(inner, target),
        Statement::If {
            condition,
            then_body,
            else_body,
        } => {
            expr_mentions_var(condition, target)
                || stmts_mention_var(then_body, target)
                || stmts_mention_var(else_body, target)
        }
        Statement::Match { scrutinee, arms } => {
            expr_mentions_var(scrutinee, target)
                || arms.iter().any(|arm| {
                    let bound = matches!(
                        &arm.pattern,
                        Pattern::Variant {
                            binding: Some(b),
                            ..
                        } if b == target
                    );
                    !bound && stmts_mention_var(&arm.body, target)
                })
        }
        Statement::While { condition, body } => {
            expr_mentions_var(condition, target) || stmts_mention_var(body, target)
        }
        Statement::For {
            name,
            iterable,
            body,
        } => {
            expr_mentions_var(iterable, target) || (name != target && stmts_mention_var(body, target))
        }
    })
}

fn collect_all_reads_in_stmts(stmts: &[Statement], reads: &mut HashSet<String>) {
    for stmt in stmts {
        match stmt {
            Statement::Let { value, .. }
            | Statement::Expr(value)
            | Statement::Return(Some(value)) => add_expr_reads(value, reads),
            Statement::Return(None) | Statement::Break | Statement::Continue => {}
            Statement::Block(inner) => collect_all_reads_in_stmts(inner, reads),
            Statement::If {
                condition,
                then_body,
                else_body,
            } => {
                add_expr_reads(condition, reads);
                collect_all_reads_in_stmts(then_body, reads);
                collect_all_reads_in_stmts(else_body, reads);
            }
            Statement::Match { scrutinee, arms } => {
                add_expr_reads(scrutinee, reads);
                for arm in arms {
                    let mut sub = HashSet::new();
                    collect_all_reads_in_stmts(&arm.body, &mut sub);
                    if let Pattern::Variant {
                        binding: Some(b), ..
                    } = &arm.pattern
                    {
                        sub.remove(b);
                    }
                    reads.extend(sub);
                }
            }
            Statement::While { condition, body } => {
                add_expr_reads(condition, reads);
                collect_all_reads_in_stmts(body, reads);
            }
            Statement::For {
                name,
                iterable,
                body,
            } => {
                add_expr_reads(iterable, reads);
                let mut sub = HashSet::new();
                collect_all_reads_in_stmts(body, &mut sub);
                sub.remove(name);
                reads.extend(sub);
            }
        }
    }
}


fn expr_has_compiler_marker(expr: &Expr) -> bool {
    match expr {
        Expr::Variable(n) => n.starts_with("__cel_"),
        Expr::Call { callee, arguments } => {
            if let Expr::Variable(fname) = unwrap_groups(callee) {
                if fname.starts_with("__cel_")
                    && !matches!(
                        fname.as_str(),
                        "__cel_format_values" | "__cel_codec_to_json" | "__cel_codec_to_term"
                    )
                {
                    return true;
                }
            } else if expr_has_compiler_marker(callee) {
                return true;
            }
            arguments.iter().any(expr_has_compiler_marker)
        }
        Expr::Group(i)
        | Expr::Typed { expression: i, .. }
        | Expr::Field { base: i, .. }
        | Expr::Unary { operand: i, .. } => expr_has_compiler_marker(i),
        Expr::Binary { left, right, .. } => {
            expr_has_compiler_marker(left) || expr_has_compiler_marker(right)
        }
        _ => false,
    }
}

impl<'a> Eliminator<'a> {
    fn eliminate_expr(
        &mut self,
        expr: &mut Expr,
        live_after: &HashSet<String>,
        return_keep: &HashSet<String>,
        outer_locals: &HashSet<String>,
    ) {
        if let Expr::Case { scrutinee, arms } = expr {
            let mut arms_reads = live_after.clone();
            for arm in arms.iter() {
                let mut sub = compute_block_liveness(&arm.body, live_after, None);
                if let Pattern::Variant { binding: Some(b), .. } = &arm.pattern {
                    sub.remove(b);
                }
                arms_reads.extend(sub);
            }
            self.eliminate_expr(scrutinee, &arms_reads, return_keep, outer_locals);
            for arm in arms {
                let ctx = LoopLive {
                    break_out: live_after,
                    continue_out: live_after,
                    return_keep,
                };
                let mut arm_locals = outer_locals.clone();
                if let Pattern::Variant { binding: Some(b), .. } = &arm.pattern {
                    arm_locals.remove(b);
                }
                let (rewritten, _) =
                    self.eliminate_block(&arm.body, live_after, Some(ctx), &arm_locals, true);
                arm.body = rewritten;
            }
            return;
        }
        if let Expr::Try(t) = expr {
            let after_reads = compute_block_liveness(&t.after_body, live_after, None);
            let mut handler_reads = after_reads.clone();
            if let Some((scrut, _, matcher)) = &t.catch_matcher {
                let mut sub = HashSet::new();
                add_expr_reads(matcher, &mut sub);
                sub.remove(scrut);
                handler_reads.extend(sub);
            }
            let mut of_reads = HashSet::new();
            if let Some((scrut, matcher)) = &t.of_matcher {
                add_expr_reads(matcher, &mut of_reads);
                of_reads.remove(scrut);
            }
            let mut body_live_out = live_after.clone();
            body_live_out.extend(after_reads.iter().cloned());
            body_live_out.extend(of_reads);
            body_live_out.extend(handler_reads.iter().cloned());
            let mut body_outer = outer_locals.clone();
            for v in &handler_reads {
                body_outer.remove(v);
            }
            let mut body_ret_keep = return_keep.clone();
            body_ret_keep.extend(after_reads.iter().cloned());
            let body_ctx = LoopLive {
                break_out: &body_live_out,
                continue_out: &body_live_out,
                return_keep: &body_ret_keep,
            };
            let (new_body, _) =
                self.eliminate_block(&t.body, &body_live_out, Some(body_ctx), &body_outer, true);
            t.body = new_body;
            if let Some((_, matcher)) = &mut t.of_matcher {
                let mut of_live = live_after.clone();
                of_live.extend(after_reads.iter().cloned());
                self.eliminate_expr(matcher, &of_live, &body_ret_keep, outer_locals);
            }
            if let Some((_, _, matcher)) = &mut t.catch_matcher {
                let mut catch_live = live_after.clone();
                catch_live.extend(after_reads.iter().cloned());
                self.eliminate_expr(matcher, &catch_live, &body_ret_keep, outer_locals);
            }
            let after_ctx = LoopLive {
                break_out: live_after,
                continue_out: live_after,
                return_keep,
            };
            let (new_after, _) =
                self.eliminate_block(&t.after_body, live_after, Some(after_ctx), outer_locals, false);
            t.after_body = new_after;
            return;
        }
        // Conservative sibling-read preservation: any variable read anywhere inside this
        // compound expression is kept live across nested `Expr::Case` arms inside children.
        let mut expr_live = live_after.clone();
        add_expr_reads(expr, &mut expr_live);
        crate::ast_walk::children(expr, &mut |child| {
            self.eliminate_expr(child, &expr_live, return_keep, outer_locals);
        });
    }

    fn eliminate_block(
        &mut self,
        stmts: &[Statement],
        live_out: &HashSet<String>,
        loop_ctx: Option<LoopLive<'_>>,
        outer_locals: &HashSet<String>,
        tail_produces_value: bool,
    ) -> (Vec<Statement>, HashSet<String>) {
        let mut live = live_out.clone();
        let mut rev_out: Vec<Statement> = Vec::with_capacity(stmts.len());
        let return_keep = loop_ctx.map_or_else(HashSet::new, |c| c.return_keep.clone());
        let mut scope_locals = outer_locals.clone();
        for s in stmts {
            if let Statement::Let { name, .. } = s {
                if name != "state" {
                    scope_locals.insert(name.clone());
                }
            }
        }
        let total = stmts.len();

        for (rev_idx, stmt) in stmts.iter().enumerate().rev() {
            let is_value_tail = tail_produces_value && rev_idx + 1 == total;
            match stmt {
                Statement::Let { name, ty, value } => {
                    if name.starts_with("__cel_") || expr_has_compiler_marker(value) || live.contains(name) || stmts_mention_var(&rev_out, name) {
                        live.remove(name);
                        let mut val = value.clone();
                        self.eliminate_expr(&mut val, &live, &return_keep, &scope_locals);
                        add_expr_reads(&val, &mut live);
                        rev_out.push(Statement::Let {
                            name: name.clone(),
                            ty: ty.clone(),
                            value: val,
                        });
                    } else {
                        self.changed = true;
                        let mut val = value.clone();
                        self.eliminate_expr(&mut val, &live, &return_keep, &scope_locals);
                        let mut effects = Vec::new();
                        extract_effects(&val, &self.enum_owners, &mut effects);
                        if !effects.is_empty() {
                            // Recurse on extracted blocks/matches so nested dead bindings vanish too.
                            let (cleaned_effects, eff_live) = self.eliminate_block(
                                &effects,
                                &live,
                                loop_ctx,
                                &scope_locals,
                                false,
                            );
                            live = eff_live;
                            for eff in cleaned_effects.into_iter().rev() {
                                rev_out.push(eff);
                            }
                        }
                    }
                }
                Statement::Expr(Expr::Binary {
                    operator,
                    left,
                    right,
                }) if !is_value_tail
                    && operator == "="
                    && matches!(unwrap_groups(left), Expr::Variable(_)) =>
                {
                    let Expr::Variable(target) = unwrap_groups(left) else {
                        unreachable!()
                    };
                    if target == "state" || live.contains(target) || !scope_locals.contains(target) {
                        if target != "state" {
                            live.remove(target);
                        }
                        let mut rhs = (**right).clone();
                        self.eliminate_expr(&mut rhs, &live, &return_keep, &scope_locals);
                        add_expr_reads(&rhs, &mut live);
                        rev_out.push(Statement::Expr(Expr::Binary {
                            operator: "=".into(),
                            left: left.clone(),
                            right: Box::new(rhs),
                        }));
                    } else {
                        self.changed = true;
                        let mut rhs = (**right).clone();
                        self.eliminate_expr(&mut rhs, &live, &return_keep, &scope_locals);
                        let mut effects = Vec::new();
                        extract_effects(&rhs, &self.enum_owners, &mut effects);
                        if !effects.is_empty() {
                            let (cleaned_effects, eff_live) = self.eliminate_block(
                                &effects,
                                &live,
                                loop_ctx,
                                &scope_locals,
                                false,
                            );
                            live = eff_live;
                            for eff in cleaned_effects.into_iter().rev() {
                                rev_out.push(eff);
                            }
                        }
                    }
                }
                Statement::Expr(expr) => {
                    let mut e = expr.clone();
                    self.eliminate_expr(&mut e, &live, &return_keep, &scope_locals);
                    if !is_value_tail && is_pure_trap_free(&e, &self.enum_owners) {
                        self.changed = true;
                    } else {
                        add_expr_reads(&e, &mut live);
                        rev_out.push(Statement::Expr(e));
                    }
                }
                Statement::Return(expr) => {
                    live = return_keep.clone();
                    let mut opt_e = expr.clone();
                    if let Some(e) = &mut opt_e {
                        self.eliminate_expr(e, &live, &return_keep, &scope_locals);
                        add_expr_reads(e, &mut live);
                    }
                    rev_out.push(Statement::Return(opt_e));
                }
                Statement::Break => {
                    if let Some(ctx) = loop_ctx {
                        live = ctx.break_out.clone();
                    }
                    rev_out.push(Statement::Break);
                }
                Statement::Continue => {
                    if let Some(ctx) = loop_ctx {
                        live = ctx.continue_out.clone();
                    }
                    rev_out.push(Statement::Continue);
                }
                Statement::Block(inner) => {
                    let (new_inner, new_live) = self.eliminate_block(
                        inner,
                        &live,
                        loop_ctx,
                        &scope_locals,
                        is_value_tail,
                    );
                    live = new_live;
                    if new_inner.is_empty() && !is_value_tail {
                        self.changed = true;
                    } else {
                        rev_out.push(Statement::Block(new_inner));
                    }
                }
                Statement::If {
                    condition,
                    then_body,
                    else_body,
                } => {
                    let (new_then, then_live) = self.eliminate_block(
                        then_body,
                        &live,
                        loop_ctx,
                        &scope_locals,
                        is_value_tail,
                    );
                    let (new_else, else_live) = self.eliminate_block(
                        else_body,
                        &live,
                        loop_ctx,
                        &scope_locals,
                        is_value_tail,
                    );
                    let mut joined = then_live;
                    joined.extend(else_live);
                    let mut cond = condition.clone();
                    self.eliminate_expr(&mut cond, &joined, &return_keep, &scope_locals);
                    if new_then.is_empty()
                        && new_else.is_empty()
                        && !is_value_tail
                        && is_pure_trap_free(&cond, &self.enum_owners)
                    {
                        self.changed = true;
                        live = joined;
                    } else {
                        add_expr_reads(&cond, &mut joined);
                        live = joined;
                        rev_out.push(Statement::If {
                            condition: cond,
                            then_body: new_then,
                            else_body: new_else,
                        });
                    }
                }
                Statement::Match { scrutinee, arms } => {
                    let mut joined = HashSet::new();
                    let mut new_arms = Vec::with_capacity(arms.len());
                    for arm in arms {
                        let mut arm_locals = scope_locals.clone();
                        if let Pattern::Variant {
                            binding: Some(b), ..
                        } = &arm.pattern
                        {
                            arm_locals.remove(b);
                        }
                        let (new_body, mut arm_live) = self.eliminate_block(
                            &arm.body,
                            &live,
                            loop_ctx,
                            &arm_locals,
                            is_value_tail,
                        );
                        if let Pattern::Variant {
                            binding: Some(b), ..
                        } = &arm.pattern
                        {
                            arm_live.remove(b);
                        }
                        joined.extend(arm_live);
                        new_arms.push(MatchArm {
                            pattern: arm.pattern.clone(),
                            body: new_body,
                        });
                    }
                    let mut scrut = scrutinee.clone();
                    self.eliminate_expr(&mut scrut, &joined, &return_keep, &scope_locals);
                    add_expr_reads(&scrut, &mut joined);
                    live = joined;
                    rev_out.push(Statement::Match {
                        scrutinee: scrut,
                        arms: new_arms,
                    });
                }
                Statement::While { condition, body } => {
                    let header_live = solve_while_liveness(condition, body, &live, &return_keep);
                    let inner_ctx = LoopLive {
                        break_out: &live,
                        continue_out: &header_live,
                        return_keep: &return_keep,
                    };
                    let (new_body, mut body_live) = self.eliminate_block(
                        body,
                        &header_live,
                        Some(inner_ctx),
                        &scope_locals,
                        false,
                    );
                    body_live.extend(live.iter().cloned());
                    let mut cond = condition.clone();
                    self.eliminate_expr(&mut cond, &body_live, &return_keep, &scope_locals);
                    add_expr_reads(&cond, &mut body_live);
                    live = body_live;
                    rev_out.push(Statement::While {
                        condition: cond,
                        body: new_body,
                    });
                }
                Statement::For {
                    name,
                    iterable,
                    body,
                } => {
                    let header_live = solve_for_liveness(name, body, &live, &return_keep);
                    let inner_ctx = LoopLive {
                        break_out: &live,
                        continue_out: &header_live,
                        return_keep: &return_keep,
                    };
                    let mut loop_locals = scope_locals.clone();
                    loop_locals.remove(name);
                    let (new_body, mut body_live) = self.eliminate_block(
                        body,
                        &header_live,
                        Some(inner_ctx),
                        &loop_locals,
                        false,
                    );
                    body_live.remove(name);
                    body_live.extend(live.iter().cloned());
                    let mut iter = iterable.clone();
                    self.eliminate_expr(&mut iter, &body_live, &return_keep, &scope_locals);
                    add_expr_reads(&iter, &mut body_live);
                    live = body_live;
                    rev_out.push(Statement::For {
                        name: name.clone(),
                        iterable: iter,
                        body: new_body,
                    });
                }
            }
        }

        rev_out.reverse();
        (rev_out, live)
    }
}

pub fn eliminate_program(program: &Program) -> Option<Program> {
    eliminate_program_with_retained(program, None)
}

pub fn eliminate_program_with_retained(
    program: &Program,
    retained: Option<(&str, &[String])>,
) -> Option<Program> {
    let enum_owners: HashSet<&str> = program
        .types
        .iter()
        .filter_map(|d| match d {
            TypeDecl::Enum(e) => Some(e.name.as_str()),
            TypeDecl::Struct(_) => None,
        })
        .collect();
    let mut elim = Eliminator {
        enum_owners,
        changed: false,
    };
    let mut cloned = program.clone();
    for item in &mut cloned.items {
        match item {
            Item::Function(f) if f.type_params.is_empty() => {
                let mut exit_live = HashSet::new();
                if let Some((entry_name, names)) = retained {
                    if f.name == entry_name {
                        for n in names {
                            exit_live.insert(n.clone());
                        }
                    }
                }
                let ctx = LoopLive {
                    break_out: &exit_live,
                    continue_out: &exit_live,
                    return_keep: &exit_live,
                };
                let empty_locals = HashSet::new();
                let (new_body, _) = elim.eliminate_block(
                    &f.body,
                    &exit_live,
                    Some(ctx),
                    &empty_locals,
                    f.output.is_some(),
                );
                f.body = new_body;
            }
            Item::Actor(a) if a.type_params.is_empty() => {
                let mut actor_keep = HashSet::new();
                actor_keep.insert("state".into());
                for h in &mut a.handlers {
                    let ctx = LoopLive {
                        break_out: &actor_keep,
                        continue_out: &actor_keep,
                        return_keep: &actor_keep,
                    };
                    let empty_locals = HashSet::new();
                    let (new_body, _) = elim.eliminate_block(
                        &h.body,
                        &actor_keep,
                        Some(ctx),
                        &empty_locals,
                        h.output.is_some(),
                    );
                    h.body = new_body;
                }
            }
            _ => {}
        }
    }
    elim.changed.then_some(cloned)
}

#[allow(clippy::too_many_arguments)]
fn collect_warnings_in_block(
    fn_name: &str,
    stmts: &[Statement],
    live_out: &HashSet<String>,
    loop_ctx: Option<LoopLive<'_>>,
    outer_scope: &[String],
    spans: Option<&FunctionSpans>,
    is_root_block: bool,
    warnings: &mut Vec<UnusedVarWarning>,
) {
    // Precompute suffix liveness after each statement `idx` (`suffix_live[idx]` = live AFTER `stmts[idx]`).
    let n = stmts.len();
    let mut suffix_live: Vec<HashSet<String>> = vec![HashSet::new(); n];
    let mut cur_live = live_out.clone();
    for idx in (0..n).rev() {
        suffix_live[idx] = cur_live.clone();
        cur_live = compute_block_liveness(&stmts[idx..=idx], &cur_live, loop_ctx);
    }

    let mut scope_names: Vec<String> = outer_scope.to_vec();
    let return_keep = loop_ctx.map_or_else(HashSet::new, |c| c.return_keep.clone());
    for (idx, stmt) in stmts.iter().enumerate() {
        let after_stmt = &suffix_live[idx];
        let stmt_loc = if is_root_block {
            spans.and_then(|s| {
                s.body_statements
                    .get(idx)
                    .or_else(|| s.statements.get(idx))
                    .copied()
            })
        } else {
            None
        }
        .or_else(|| spans.map(|s| s.decl))
        .filter(|l| l.line > 0);
        let file = spans
            .filter(|s| !s.file.is_empty())
            .map(|s| s.file.clone());

        match stmt {
            Statement::Let { name, value, .. } => {
                collect_warnings_in_expr(fn_name, value, &return_keep, &scope_names, spans, stmt_loc, warnings);
                if !name.starts_with('_') && !after_stmt.contains(name) {
                    let mut later_reads = HashSet::new();
                    collect_all_reads_in_stmts(&stmts[idx + 1..], &mut later_reads);
                    if !later_reads.contains(name) {
                        warnings.push(UnusedVarWarning {
                        function: fn_name.to_owned(),
                        name: name.clone(),
                        outer_typo_hint: find_outer_typo(name, &scope_names),
                        location: stmt_loc,
                        file,
                        });
                    }
                }
                if !scope_names.contains(name) {
                    scope_names.push(name.clone());
                }
            }
            Statement::Expr(expr) | Statement::Return(Some(expr)) => {
                collect_warnings_in_expr(fn_name, expr, &return_keep, &scope_names, spans, stmt_loc, warnings);
            }
            Statement::Block(inner) => {
                collect_warnings_in_block(
                    fn_name,
                    inner,
                    after_stmt,
                    loop_ctx,
                    &scope_names,
                    spans,
                    false,
                    warnings,
                );
            }
            Statement::If {
                condition,
                then_body,
                else_body,
            } => {
                collect_warnings_in_expr(
                    fn_name,
                    condition,
                    &return_keep,
                    &scope_names,
                    spans,
                    stmt_loc,
                    warnings,
                );
                collect_warnings_in_block(
                    fn_name,
                    then_body,
                    after_stmt,
                    loop_ctx,
                    &scope_names,
                    spans,
                    false,
                    warnings,
                );
                collect_warnings_in_block(
                    fn_name,
                    else_body,
                    after_stmt,
                    loop_ctx,
                    &scope_names,
                    spans,
                    false,
                    warnings,
                );
            }
            Statement::Match { scrutinee, arms } => {
                collect_warnings_in_expr(
                    fn_name,
                    scrutinee,
                    &return_keep,
                    &scope_names,
                    spans,
                    stmt_loc,
                    warnings,
                );
                for arm in arms {
                    let mut arm_scope = scope_names.clone();
                    if let Pattern::Variant {
                        binding: Some(b), ..
                    } = &arm.pattern
                    {
                        if b != "_" && !arm_scope.contains(b) {
                            arm_scope.push(b.clone());
                        }
                    }
                    collect_warnings_in_block(
                        fn_name,
                        &arm.body,
                        after_stmt,
                        loop_ctx,
                        &arm_scope,
                        spans,
                        false,
                        warnings,
                    );
                }
            }
            Statement::While { condition, body } => {
                collect_warnings_in_expr(
                    fn_name,
                    condition,
                    &return_keep,
                    &scope_names,
                    spans,
                    stmt_loc,
                    warnings,
                );
                let header_live = solve_while_liveness(condition, body, after_stmt, &return_keep);
                let inner_ctx = LoopLive {
                    break_out: after_stmt,
                    continue_out: &header_live,
                    return_keep: &return_keep,
                };
                collect_warnings_in_block(
                    fn_name,
                    body,
                    &header_live,
                    Some(inner_ctx),
                    &scope_names,
                    spans,
                    false,
                    warnings,
                );
            }
            Statement::For {
                name,
                iterable,
                body,
            } => {
                collect_warnings_in_expr(
                    fn_name,
                    iterable,
                    &return_keep,
                    &scope_names,
                    spans,
                    stmt_loc,
                    warnings,
                );
                let header_live = solve_for_liveness(name, body, after_stmt, &return_keep);
                let inner_ctx = LoopLive {
                    break_out: after_stmt,
                    continue_out: &header_live,
                    return_keep: &return_keep,
                };
                let mut loop_scope = scope_names.clone();
                if name != "_" && !loop_scope.contains(name) {
                    loop_scope.push(name.clone());
                }
                collect_warnings_in_block(
                    fn_name,
                    body,
                    &header_live,
                    Some(inner_ctx),
                    &loop_scope,
                    spans,
                    false,
                    warnings,
                );
            }
            Statement::Return(None) | Statement::Break | Statement::Continue => {}
        }
    }
}

fn collect_warnings_in_expr(
    fn_name: &str,
    expr: &Expr,
    return_keep: &HashSet<String>,
    scope_names: &[String],
    spans: Option<&FunctionSpans>,
    fallback_loc: Option<SourceLoc>,
    warnings: &mut Vec<UnusedVarWarning>,
) {
    if let Expr::Case { scrutinee, arms } = expr {
        collect_warnings_in_expr(
            fn_name,
            scrutinee,
            return_keep,
            scope_names,
            spans,
            fallback_loc,
            warnings,
        );
        let empty = HashSet::new();
        let ctx = LoopLive {
            break_out: &empty,
            continue_out: &empty,
            return_keep,
        };
        let synthesized_spans = spans.map(|s| FunctionSpans {
            file: s.file.clone(),
            decl: fallback_loc.unwrap_or(s.decl),
            statements: Vec::new(),
            body_statements: Vec::new(),
            calls: Vec::new(),
        });
        for arm in arms {
            let mut arm_scope = scope_names.to_vec();
            if let Pattern::Variant {
                binding: Some(b), ..
            } = &arm.pattern
            {
                if b != "_" && !arm_scope.contains(b) {
                    arm_scope.push(b.clone());
                }
            }
            collect_warnings_in_block(
                fn_name,
                &arm.body,
                &empty,
                Some(ctx),
                &arm_scope,
                synthesized_spans.as_ref().or(spans),
                false,
                warnings,
            );
        }
        return;
    }
    if let Expr::Try(t) = expr {
        let empty = HashSet::new();
        let ctx = LoopLive {
            break_out: &empty,
            continue_out: &empty,
            return_keep,
        };
        let synthesized_spans = spans.map(|s| FunctionSpans {
            file: s.file.clone(),
            decl: fallback_loc.unwrap_or(s.decl),
            statements: Vec::new(),
            body_statements: Vec::new(),
            calls: Vec::new(),
        });
        let mut body_live_out = HashSet::new();
        collect_all_reads_in_stmts(&t.after_body, &mut body_live_out);
        if let Some((scrut, matcher)) = &t.of_matcher {
            let mut sub = HashSet::new();
            add_expr_reads(matcher, &mut sub);
            sub.remove(scrut);
            body_live_out.extend(sub);
        }
        if let Some((scrut, _, matcher)) = &t.catch_matcher {
            let mut sub = HashSet::new();
            add_expr_reads(matcher, &mut sub);
            sub.remove(scrut);
            body_live_out.extend(sub);
        }
        collect_warnings_in_block(
            fn_name,
            &t.body,
            &body_live_out,
            Some(ctx),
            scope_names,
            synthesized_spans.as_ref().or(spans),
            false,
            warnings,
        );
        if let Some((scrut, matcher)) = &t.of_matcher {
            let mut sub_scope = scope_names.to_vec();
            sub_scope.push(scrut.clone());
            collect_warnings_in_expr(
                fn_name,
                matcher,
                return_keep,
                &sub_scope,
                spans,
                fallback_loc,
                warnings,
            );
        }
        if let Some((scrut, _, matcher)) = &t.catch_matcher {
            let mut sub_scope = scope_names.to_vec();
            sub_scope.push(scrut.clone());
            collect_warnings_in_expr(
                fn_name,
                matcher,
                return_keep,
                &sub_scope,
                spans,
                fallback_loc,
                warnings,
            );
        }
        collect_warnings_in_block(
            fn_name,
            &t.after_body,
            &empty,
            Some(ctx),
            scope_names,
            synthesized_spans.as_ref().or(spans),
            false,
            warnings,
        );
        return;
    }
    let mut children = Vec::new();
    let mut cloned = expr.clone();
    crate::ast_walk::children(&mut cloned, &mut |child| children.push(child.clone()));
    for child in &children {
        collect_warnings_in_expr(
            fn_name,
            child,
            return_keep,
            scope_names,
            spans,
            fallback_loc,
            warnings,
        );
    }
}

/// Collect `W_UNUSED_VAR` diagnostics across concrete functions and Actor handlers.
/// Only invoked when `--warn-unused` is explicitly enabled.
pub fn collect_unused_warnings(program: &Program) -> Vec<UnusedVarWarning> {
    let mut warnings = Vec::new();
    for item in &program.items {
        match item {
            Item::Function(f) => {
                if !f.type_params.is_empty() || f.name.starts_with("__cel_const_") {
                    continue;
                }
                let outer: Vec<String> = f.params.iter().map(|p| p.name.clone()).collect();
                let empty = HashSet::new();
                let ctx = LoopLive {
                    break_out: &empty,
                    continue_out: &empty,
                    return_keep: &empty,
                };
                collect_warnings_in_block(
                    &f.name,
                    &f.body,
                    &empty,
                    Some(ctx),
                    &outer,
                    program.spans.get(&f.name),
                    true,
                    &mut warnings,
                );
            }
            Item::Actor(a) if a.type_params.is_empty() => {
                let state_names: Vec<String> = a.state.iter().map(|s| s.name.clone()).collect();
                let mut actor_keep = HashSet::new();
                actor_keep.insert("state".into());
                for h in &a.handlers {
                    let mut outer = state_names.clone();
                    for p in &h.params {
                        outer.push(p.name.clone());
                    }
                    let ctx = LoopLive {
                        break_out: &actor_keep,
                        continue_out: &actor_keep,
                        return_keep: &actor_keep,
                    };
                    let key = actor_handler_span_key(&a.name, &h.name);
                    collect_warnings_in_block(
                        &key,
                        &h.body,
                        &actor_keep,
                        Some(ctx),
                        &outer,
                        program.spans.get(&key),
                        true,
                        &mut warnings,
                    );
                }
            }
            _ => {}
        }
    }
    warnings
}
